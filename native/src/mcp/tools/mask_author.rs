use std::rc::Rc;

use gpui_kit::{AppContext, AsyncApp};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::app::strip;
use super::look::{self, State};
use super::mask_inspect::{self, NO_DEPTH};
use super::{Answer, args, edit};
use crate::masks::segment::{self, MaskPhotoContext, PortraitPart, PortraitRequest, RefineMethod};
use crate::mcp::session::{ACTIVE_MASK, Held, Hub, NO_PHOTO, Trial, run_detached};
use crate::semantics::sam3::JobOwner;
use crate::ui::driver::Driver;

/// The adjustments a mask's `values` take, as LightCraft's `mask.adjust` names them.
const LOCAL: [&str; 20] = [
    "exposure", "contrast", "highlights", "shadows", "whites", "blacks", "temp", "tint", "texture", "clarity", "dehaze", "hue", "saturation", "sharpness", "noise", "moire", "defringe", "color_hue", "color_sat", "amount",
];
const COMBINE: [&str; 3] = ["add", "subtract", "intersect"];
/// The feather a depth source gets unless asked, in the z units of its lo and hi.
const DEPTH_FEATHER: f64 = 0.05;

/// One change to a mask: made, patched or deleted, from a model's selection, depth or its own fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MaskPatch {
    id: Option<u32>,
    delete: Option<bool>,
    source: Option<Source>,
    name: Option<String>,
    visible: Option<bool>,
    invert: Option<bool>,
    values: Option<Map<String, Value>>,
    edge: Option<Edge>,
    components: Option<Vec<ComponentOp>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Person {
    One(i64),
    Named(String),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Source {
    Portrait {
        person: Option<Person>,
        people_rev: Option<String>,
        target: String,
    },
    Sam3 {
        text: Option<String>,
        points: Option<Vec<[f64; 2]>>,
        exclude: Option<Vec<[f64; 2]>>,
        #[serde(rename = "box")]
        rect: Option<[f64; 4]>,
        scope: Option<String>,
    },
    Depth {
        lo: f64,
        hi: f64,
        feather: Option<f64>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edge {
    shift: Option<f64>,
    feather: Option<f64>,
    refine: Option<Refine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refine {
    method: Option<String>,
    amount: Option<f64>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum ComponentOp {
    Add { source: Source, invert: Option<bool> },
    Subtract { source: Source, invert: Option<bool> },
    Intersect { source: Source, invert: Option<bool> },
    Set { component: usize, source: Option<Source>, invert: Option<bool>, combine: Option<String> },
    Delete { component: usize },
}

impl ComponentOp {
    fn source(&self) -> Option<&Source> {
        match self {
            ComponentOp::Add { source, .. } | ComponentOp::Subtract { source, .. } | ComponentOp::Intersect { source, .. } => Some(source),
            ComponentOp::Set { source, .. } => source.as_ref(),
            ComponentOp::Delete { .. } => None,
        }
    }
}

impl Edge {
    fn method(&self) -> Result<RefineMethod, String> {
        match self.refine.as_ref().and_then(|r| r.method.as_deref()) {
            None => Ok(RefineMethod::Auto),
            Some(name) => RefineMethod::from_name(name).ok_or_else(|| format!("refine method is auto, off, guided or vitmatte, not {name}")),
        }
    }

    fn amount(&self) -> Option<f64> {
        self.refine.as_ref().and_then(|r| r.amount)
    }

    fn check(&self) -> Result<(), String> {
        if self.shift.is_some_and(|v| !(-100.0..=100.0).contains(&v)) {
            return Err("edge shift is -100 to 100: below 0 tightens the edge inward, above 0 lets it out".into());
        }
        if self.feather.is_some_and(|v| !(0.0..=100.0).contains(&v)) {
            return Err("edge feather is 0 to 100".into());
        }
        if self.amount().is_some_and(|v| !(0.0..=100.0).contains(&v)) {
            return Err("edge refine amount is 0 to 100".into());
        }
        self.method().map(|_| ())
    }

    /// The `edge` an AI shape stores: the shift and feather when either is given, else `base`.
    fn of(edge: Option<&Edge>, base: f64) -> f64 {
        match edge.filter(|e| e.shift.is_some() || e.feather.is_some()) {
            Some(e) => (e.shift.unwrap_or(0.0) + e.feather.unwrap_or(0.0)).clamp(-100.0, 100.0),
            None => base,
        }
    }

    /// The mask's Refine Edges amount the patch asks for: none for refine off, else the amount given or `default`.
    fn refine(edge: Option<&Edge>, default: Option<f64>) -> Result<Option<f64>, String> {
        let method = edge.map(Edge::method).transpose()?.unwrap_or_default();
        Ok(match method {
            RefineMethod::Off => Some(0.0),
            _ => edge.and_then(Edge::amount).or(default),
        })
    }
}

/// A source worked out: the shape it stores and what it sets on the mask beside it.
struct Resolved {
    shape: Value,
    name: Option<String>,
    refine: Option<f64>,
    invert: bool,
    method: Option<String>,
    fallback: Option<String>,
}

fn unit(points: &[[f64; 2]]) -> bool {
    points.iter().flatten().all(|v| (0.0..=1.0).contains(v))
}

fn depth_source(lo: f64, hi: f64, feather: Option<f64>) -> Result<Resolved, String> {
    if !(0.0..=1.0).contains(&lo) || !(0.0..=1.0).contains(&hi) || lo >= hi {
        return Err("a depth source takes 0 <= lo < hi <= 1, in the z look depth samples".into());
    }
    let feather = feather.unwrap_or(DEPTH_FEATHER);
    if !(0.0..=1.0).contains(&feather) {
        return Err("a depth source's feather is 0 to 1, in z".into());
    }
    if !crate::depth::can_estimate() {
        return Err(format!("a depth source needs a depth model: {NO_DEPTH}"));
    }
    Ok(Resolved { shape: json!({"kind": "depthRange", "lo": lo, "hi": hi, "feather": feather}), name: Some("Depth".into()), refine: None, invert: false, method: Some("depth".into()), fallback: None })
}

struct Sam3Ask<'a> {
    text: Option<&'a str>,
    points: &'a [[f64; 2]],
    exclude: &'a [[f64; 2]],
    rect: Option<[f64; 4]>,
    scope: Option<&'a str>,
}

impl Sam3Ask<'_> {
    /// The params of the `mask.add` the SAM 3 resolver reads.
    fn params(&self) -> Result<Value, String> {
        let clicked = !self.points.is_empty() || !self.exclude.is_empty() || self.rect.is_some();
        if !unit(self.points) || !unit(self.exclude) || self.rect.is_some_and(|r| r.iter().any(|v| !(0.0..=1.0).contains(v))) {
            return Err("sam3 points, exclude and box are 0-1 of the uncropped photo".into());
        }
        match (self.text.map(str::trim).filter(|t| !t.is_empty()), clicked) {
            (Some(_), true) => Err("a sam3 source selects by text, or by points and box, not both".into()),
            (None, false) => Err("a sam3 source needs text, points or box".into()),
            (Some(_), false) if self.scope.is_some() => Err("scope picks among the selections of clicks; text selects everything it names".into()),
            (Some(text), false) => {
                let kind = match crate::semantics::sam3::target_by_key(text) {
                    Some(_) => text.to_ascii_lowercase(),
                    None => "prompt".into(),
                };
                Ok(json!({"kind": kind, "text": text}))
            }
            (None, true) => Ok(strip(json!({"kind": "object", "points": self.points, "exclude": self.exclude, "box": self.rect, "scope": self.scope}))),
        }
    }
}

async fn sam3_source(held: &Held, driver: &Driver, cx: &mut AsyncApp, ask: &Sam3Ask<'_>, edge: Option<&Edge>) -> Result<Resolved, String> {
    let mut params = ask.params()?;
    let method = edge.map(Edge::method).transpose()?.unwrap_or_default();
    let Some(mut post) = edit::resolve_sam3_mask_params(held, driver, cx, "mask.add", &mut params).await? else {
        let kind = params["kind"].as_str().unwrap_or("subject").to_string();
        return Ok(Resolved {
            shape: json!({"kind": kind}),
            name: Some(kind.clone()),
            refine: Edge::refine(edge, None)?,
            invert: false,
            method: Some("semantics".into()),
            fallback: Some(format!("SAM 3 isn't installed, so the scene's own {kind} matte was used")),
        });
    };
    let mut used = "sam3";
    let mut fallback = None;
    if method == RefineMethod::VitMatte {
        let target_label = ask.text.unwrap_or("subject").to_string();
        let seg: Option<lightcraft_develop::SegMask> = serde_json::from_value(params["seg"].clone()).ok();
        if let Some(logits) = seg.as_ref().and_then(|s| s.logits()) {
            let side = seg.as_ref().map_or(0, |s| s.side as usize);
            let input = mask_inspect::portrait_input(held, driver, cx).await?;
            let (tiles, ran, reason) = cx
                .background_spawn(async move {
                    segment::refine_with_vitmatte_for_target(
                        &input.shot.rgba,
                        input.shot.width as usize,
                        input.shot.height as usize,
                        &logits,
                        side,
                        &target_label,
                        RefineMethod::VitMatte,
                    )
                })
                .await?;
            if !tiles.is_empty() {
                post.details = tiles;
                used = ran;
            }
            fallback = reason;
        }
    }
    let name = post.rename.clone().or_else(|| (params["kind"] == "prompt").then(|| params["text"].as_str().unwrap_or_default().to_string()));
    let default = Some(post.refine).filter(|v| *v > 0.0);
    Ok(Resolved {
        shape: edit::sam3_shape(&params, &post.details, Edge::of(edge, 0.0)),
        name,
        refine: Edge::refine(edge, default)?,
        invert: post.invert_component,
        method: Some(used.into()),
        fallback,
    })
}

struct PortraitAsk<'a> {
    person: Option<&'a Person>,
    people_rev: Option<&'a str>,
    target: &'a str,
}

impl PortraitAsk<'_> {
    fn part(&self) -> Result<PortraitPart, String> {
        PortraitPart::from_key(self.target).ok_or_else(|| {
            let all = PortraitPart::ALL.map(PortraitPart::key).join(", ");
            match PortraitPart::suggest(self.target) {
                Some(close) => format!("unknown portrait target {}; did you mean {close}? targets are {all}", self.target),
                None => format!("unknown portrait target {}; targets are {all}", self.target),
            }
        })
    }

    /// The person, 0-based, a 1-based number from `look people` names; none for everyone.
    fn person(&self) -> Result<Option<usize>, String> {
        match self.person {
            None => Ok(None),
            Some(Person::One(n)) if *n >= 1 => Ok(usize::try_from(*n - 1).ok()),
            Some(Person::One(n)) => Err(format!("person counts from 1, as look people numbers them, so not {n}")),
            Some(Person::Named(all)) if all == "all" => Ok(None),
            Some(Person::Named(other)) => Err(format!("person is a number from look people or \"all\", not {other}")),
        }
    }
}

async fn portrait_source(held: &Held, driver: &Driver, cx: &mut AsyncApp, ask: &PortraitAsk<'_>, edge: Option<&Edge>) -> Result<Resolved, String> {
    let part = ask.part()?;
    let person = ask.person()?;
    let refine = edge.map(Edge::method).transpose()?.unwrap_or_default();
    let input = mask_inspect::portrait_input(held, driver, cx).await?;
    if person.is_some() || ask.people_rev.is_some() {
        let found = mask_inspect::find_people(&input, cx).await?;
        if let Some(rev) = ask.people_rev.filter(|rev| *rev != found.rev) {
            return Err(format!("the people found in this photo changed since people_rev {rev} (now {}); run look people again", found.rev));
        }
        if let Some(i) = person.filter(|i| *i >= found.boxes.len()) {
            return Err(format!("no person {}: look people finds {} in this photo", i + 1, found.boxes.len()));
        }
    }
    let request = PortraitRequest { part, person, refine };
    let out = cx
        .background_spawn(async move {
            let ctx = MaskPhotoContext {
                path: &input.path,
                rgba: &input.shot.rgba,
                w: input.shot.width as usize,
                h: input.shot.height as usize,
                decoded: input.decoded.as_ref(),
                settings: Some(&input.settings),
                look_hash: input.look_hash,
            };
            segment::build_portrait_mask(&ctx, &request, JobOwner::Mcp)
        })
        .await?;
    Ok(Resolved {
        shape: json!({"kind": "prompt", "text": part.key().replace('_', " "), "seg": out.seg, "detail": out.details, "edge": Edge::of(edge, out.edge)}),
        name: Some(out.name),
        refine: Edge::refine(edge, Some(out.refine_strength))?,
        invert: false,
        method: Some(out.method.to_string()),
        fallback: out.fallback_reason,
    })
}

async fn resolve(held: &Held, driver: &Driver, cx: &mut AsyncApp, source: &Source, edge: Option<&Edge>) -> Result<Resolved, String> {
    match source {
        Source::Depth { lo, hi, feather } => depth_source(*lo, *hi, *feather),
        Source::Sam3 { text, points, exclude, rect, scope } => {
            let ask = Sam3Ask { text: text.as_deref(), points: points.as_deref().unwrap_or_default(), exclude: exclude.as_deref().unwrap_or_default(), rect: *rect, scope: scope.as_deref() };
            sam3_source(held, driver, cx, &ask, edge).await
        }
        Source::Portrait { person, people_rev, target } => portrait_source(held, driver, cx, &PortraitAsk { person: person.as_ref(), people_rev: people_rev.as_deref(), target }, edge).await,
    }
}

/// A patch worked out as LightCraft steps, run as one change, and what they make.
pub(super) struct Plan {
    pub steps: Vec<(&'static str, Value)>,
    pub mask_id: u32,
    pub deleted: bool,
    pub method: Option<String>,
    pub fallback: Option<String>,
    pub label: String,
}

/// The steps of a patch on one mask, addressed to it, with the inversion of each of its components tracked so a
/// patch's `invert` sets rather than toggles.
struct Steps {
    id: Value,
    steps: Vec<(&'static str, Value)>,
    inverts: Vec<bool>,
    refine: Option<f64>,
    method: Option<String>,
    fallback: Option<String>,
}

impl Steps {
    fn step(&mut self, command: &'static str, mut params: Value) {
        params["id"] = self.id.clone();
        self.steps.push((command, params));
    }

    fn noted(&mut self, r: &Resolved) {
        self.method = self.method.take().or_else(|| r.method.clone());
        self.fallback = self.fallback.take().or_else(|| r.fallback.clone());
        self.refine = r.refine.or(self.refine);
    }

    fn component(&self, k: usize) -> Result<(), String> {
        match k < self.inverts.len() {
            true => Ok(()),
            false => Err(format!("no component {k}; the mask has components 0 to {}", self.inverts.len().saturating_sub(1))),
        }
    }

    fn inverted(&mut self, k: usize, invert: bool) {
        if self.inverts[k] != invert {
            self.step("mask.component", json!({"component": k, "action": "invert"}));
            self.inverts[k] = invert;
        }
    }

    fn set_shape(&mut self, k: usize, r: Resolved) {
        self.noted(&r);
        self.step("mask.update", json!({"component": k, "shape": r.shape}));
        self.inverted(k, r.invert);
    }

    fn add(&mut self, op: &str, r: Resolved, invert: bool) {
        self.noted(&r);
        let k = self.inverts.len();
        let inverted = r.invert != invert;
        self.step("mask.addComponent", json!({"op": op, "kind": "brush", "invert": inverted}));
        self.step("mask.update", json!({"component": k, "shape": r.shape}));
        self.inverts.push(inverted);
    }

    fn apply(&mut self, op: ComponentOp, resolved: &mut impl Iterator<Item = Resolved>) -> Result<(), String> {
        let mut next = || resolved.next().ok_or_else(|| "a component's source wasn't worked out".to_string());
        match op {
            ComponentOp::Add { invert, .. } => self.add("add", next()?, invert.unwrap_or(false)),
            ComponentOp::Subtract { invert, .. } => self.add("subtract", next()?, invert.unwrap_or(false)),
            ComponentOp::Intersect { invert, .. } => self.add("intersect", next()?, invert.unwrap_or(false)),
            ComponentOp::Set { component, source, invert, combine } => {
                self.component(component)?;
                if source.is_some() {
                    self.set_shape(component, next()?);
                }
                if let Some(invert) = invert {
                    self.inverted(component, invert);
                }
                if let Some(op) = combine {
                    if !COMBINE.contains(&op.as_str()) {
                        return Err(format!("combine is add, subtract or intersect, not {op}"));
                    }
                    self.step("mask.component", json!({"component": component, "action": "op", "op": op}));
                }
            }
            ComponentOp::Delete { component } => {
                self.component(component)?;
                if self.inverts.len() == 1 {
                    return Err(format!("component {component} is the mask's last; delete the mask with delete: true"));
                }
                self.step("mask.component", json!({"component": component, "action": "delete"}));
                self.inverts.remove(component);
            }
        }
        Ok(())
    }
}

impl MaskPatch {
    fn check(&self) -> Result<(), String> {
        let others = self.source.is_some() || self.name.is_some() || self.visible.is_some() || self.invert.is_some() || self.values.is_some() || self.edge.is_some() || self.components.is_some();
        match (self.delete, self.id) {
            (Some(true), None) => return Err("delete needs the mask's id".into()),
            (Some(true), Some(_)) if others => return Err("delete takes only the mask's id".into()),
            (None | Some(false), None) if self.source.is_none() => return Err("a new mask needs a source (portrait, sam3 or depth); to change a mask, give its id (look mask lists them)".into()),
            (None | Some(false), Some(_)) if !others => return Err("the patch changes nothing; give source, name, visible, invert, values, edge or components".into()),
            _ => {}
        }
        if let Some(bad) = self.values.iter().flat_map(|v| v.iter()).find(|(k, v)| !LOCAL.contains(&k.as_str()) || !v.is_number()) {
            return Err(format!("values {} isn't a mask adjustment number; masks take {}", bad.0, LOCAL.join(", ")));
        }
        self.edge.as_ref().map_or(Ok(()), Edge::check)
    }

    /// The shapes the patch sets, worked out in order (the models run here): its source, then its components'.
    async fn resolved(&self, held: &Held, driver: &Driver, cx: &mut AsyncApp) -> Result<Vec<Resolved>, String> {
        let mut out = Vec::new();
        for source in self.source.iter().chain(self.components.iter().flatten().filter_map(ComponentOp::source)) {
            out.push(resolve(held, driver, cx, source, self.edge.as_ref()).await?);
        }
        Ok(out)
    }

    /// Steps that set the edge of each of the mask's AI shapes, when the patch changes the edge and nothing else's.
    fn edges(&self, mask: &Value, s: &mut Steps) {
        let Some(edge) = self.edge.as_ref().filter(|e| e.shift.is_some() || e.feather.is_some()) else { return };
        if self.source.is_some() || self.components.is_some() {
            return;
        }
        for (k, c) in mask["components"].as_array().map_or(&[][..], Vec::as_slice).iter().enumerate() {
            if matches!(c["shape"]["kind"].as_str(), Some("object" | "prompt")) {
                let mut shape = c["shape"].clone();
                shape["edge"] = json!(Edge::of(Some(edge), 0.0));
                s.step("mask.update", json!({"component": k, "shape": shape}));
            }
        }
    }
}

/// Works out `patch` on the edit `settings` as LightCraft steps; the models it needs run here.
pub(super) async fn plan(held: &Held, driver: &Driver, cx: &mut AsyncApp, patch: MaskPatch, settings: &Value) -> Result<Plan, String> {
    patch.check()?;
    let existing = patch.id.map(|id| mask_inspect::find_mask(settings, id).cloned()).transpose()?;
    if let (Some(id), Some(true)) = (patch.id, patch.delete) {
        return Ok(Plan { steps: vec![("mask.delete", json!({"id": id}))], mask_id: id, deleted: true, method: None, fallback: None, label: format!("Delete mask {id}") });
    }
    let mut resolved = patch.resolved(held, driver, cx).await?.into_iter();
    let next_id = settings["masks"].as_array().map_or(0, |m| m.iter().filter_map(|m| m["id"].as_u64()).max().unwrap_or(0)) + 1;
    let mut s = Steps { id: json!(ACTIVE_MASK), steps: Vec::new(), inverts: Vec::new(), refine: Edge::refine(patch.edge.as_ref(), None)?, method: None, fallback: None };
    let (mask_id, inverted, label) = match &existing {
        Some(mask) => {
            let id = patch.id.unwrap_or_default();
            s.id = json!(id);
            s.inverts = mask["components"].as_array().map_or_else(Vec::new, |c| c.iter().map(|c| c["invert"].as_bool() == Some(true)).collect());
            if patch.source.is_some() {
                let first = resolved.next().ok_or("the mask's source wasn't worked out")?;
                s.set_shape(0, first);
            }
            if let Some(name) = &patch.name {
                s.step("mask.rename", json!({"name": name}));
            }
            patch.edges(mask, &mut s);
            (id, mask["invert"].as_bool() == Some(true), format!("Mask {id}"))
        }
        None => {
            let first = resolved.next().ok_or("a new mask needs a source")?;
            let name = patch.name.clone().or_else(|| first.name.clone()).unwrap_or_else(|| format!("Mask {next_id}"));
            s.steps.push(("mask.add", json!({"kind": "brush", "name": name})));
            s.inverts.push(false);
            s.set_shape(0, first);
            (u32::try_from(next_id).map_err(|e| e.to_string())?, false, format!("Add mask {name}"))
        }
    };
    for op in patch.components.into_iter().flatten() {
        s.apply(op, &mut resolved)?;
    }
    if let Some(value) = s.refine {
        s.step("mask.refine", json!({"value": value}));
    }
    if let Some(visible) = patch.visible {
        s.step("mask.visible", json!({"visible": visible}));
    }
    if patch.invert.is_some_and(|invert| invert != inverted) {
        s.step("mask.invert", json!({}));
    }
    if let Some(values) = patch.values {
        s.step("mask.adjust", json!({"values": values}));
    }
    Ok(Plan { steps: s.steps, mask_id, deleted: false, method: s.method, fallback: s.fallback, label })
}

/// The edit `patch` would leave the photo in, worked out without changing it (no history step, no sidecar).
pub(super) async fn try_patch(held: &Held, driver: &Driver, cx: &mut AsyncApp, patch: Value, now: &State) -> Result<(Value, Plan), String> {
    let patch: MaskPatch = args(patch)?;
    let facts = held.read(driver, cx, |e| e.facts.cloned()).flatten().ok_or(NO_PHOTO)?;
    let plan = plan(held, driver, cx, patch, &now.settings).await?;
    let (_, tried) = run_detached(&facts, &now.settings, &plan.steps)?;
    Ok((tried, plan))
}

/// Keeps a tried patch as a trial of the photo in `state`; its handle.
pub(super) fn keep(hub: &Hub, photo: &str, state: &str, (settings, plan): (Value, &Plan), now: &State) -> String {
    hub.store_trial(Trial { photo_id: photo.to_string(), base_state: state.to_string(), mask_id: plan.mask_id, settings, film: now.film.clone(), method: plan.method.clone(), fallback_reason: plan.fallback.clone() })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaskEdit {
    photo: Option<String>,
    if_state: Option<String>,
    preview: Option<Value>,
    label: Option<String>,
    patch: Value,
}

/// What a mask change made, as an edit answers: the mask, the model that drew it and any fallback.
struct Made {
    mask_id: u32,
    deleted: bool,
    method: Option<String>,
    fallback: Option<String>,
}

/// Makes a trial as it was worked out, without running its models again, if the photo is still in its state.
async fn commit_trial(hub: &Hub, held: &Held, driver: &Driver, cx: &mut AsyncApp, handle: &str, label: Option<String>) -> Result<Made, String> {
    let photo = held.id(driver, cx).ok_or(NO_PHOTO)?;
    let trial = hub.get_trial(handle)?;
    held.ready(driver, cx)?;
    trial.fresh(handle, &photo, &State::now(held, driver, cx)?.digest(&photo))?;
    held.expect(Some(trial.base_state.clone()));
    let label = label.unwrap_or_else(|| format!("Mask {}", trial.mask_id));
    held.replace_settings(driver, cx, trial.settings.clone(), &label, &edit::next_key("mask")).await?;
    hub.take_trial(handle)?;
    let deleted = mask_inspect::find_mask(&trial.settings, trial.mask_id).is_err();
    Ok(Made { mask_id: trial.mask_id, deleted, method: trial.method, fallback: trial.fallback_reason })
}

/// Shows the mask an agent made in the Masking panel when the photo is the one in the window.
fn select(held: &Held, driver: &Driver, cx: &mut AsyncApp, made: &Made) {
    if !held.is_ui() {
        return;
    }
    let active = (!made.deleted).then_some(made.mask_id);
    driver.act(cx, |a, cx| {
        let photo = a.develop.read(cx).photo_id.clone();
        let masks = &mut a.tools.masks;
        masks.photo_id = photo;
        masks.active = active;
        masks.error = None;
        cx.notify();
    });
}

/// `edit action=mask`: makes, patches or deletes one mask as one undo step, or makes a trial from `look compare`.
pub async fn edit_mask(hub: &Rc<Hub>, driver: &Driver, cx: &mut AsyncApp, value: Value) -> Answer {
    let p: MaskEdit = args(value)?;
    let trial = match p.patch.get("trial") {
        None => None,
        Some(_) if p.patch.as_object().is_some_and(|o| o.len() > 1) => return Err("a trial is made as it was tried; give args {trial} alone".into()),
        Some(Value::String(handle)) => Some(handle.clone()),
        Some(_) => return Err("trial is the handle look compare gave, like mT1".into()),
    };
    let held = hub.hold(driver, cx, p.photo.as_deref()).await?;
    held.expect(p.if_state.clone());
    let photo = held.id(driver, cx).ok_or(NO_PHOTO)?;
    let made = match trial {
        Some(handle) => commit_trial(hub, &held, driver, cx, &handle, p.label).await?,
        None => {
            let patch: MaskPatch = args(p.patch)?;
            let now = State::now(&held, driver, cx)?;
            let plan = plan(&held, driver, cx, patch, &now.settings).await?;
            let label = p.label.unwrap_or_else(|| plan.label.clone());
            held.run_commands_atomic(driver, cx, &plan.steps, &label, &edit::next_key("mask")).await?;
            Made { mask_id: plan.mask_id, deleted: plan.deleted, method: plan.method, fallback: plan.fallback }
        }
    };
    select(&held, driver, cx, &made);
    let now = State::now(&held, driver, cx)?;
    let mut out = json!({"photo": photo, "state": now.digest(&photo), "id": made.mask_id, "deleted": made.deleted.then_some(true), "method": made.method, "fallback": made.fallback});
    if !made.deleted
        && let Ok(stats) = mask_inspect::coverage(&held, driver, cx, &now.settings, made.mask_id).await
    {
        out["coverage_pct"] = json!(look::round(stats.coverage_pct, 2));
        out["bbox"] = mask_inspect::bbox_json(stats.bbox);
    }
    look::attach(&held, driver, cx, strip(out), p.preview.as_ref()).await
}
