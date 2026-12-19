use gpui_kit::AsyncApp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Answer, Output, args, edit};
use crate::mcp::skill;
use crate::ui::driver::Driver;

/// Each rare operation's arguments, for `guide schema`.
const SCHEMAS: &[(&str, &str)] = &[
    ("photos.folder", "{path (~ ok), wait?: bool, default true}"),
    ("photos.list", "{filter?: all|picks|rejected|edited|unedited, offset?, limit? (default 50), detail?: bool adds camera, exposure, size}"),
    ("photos.flags", "{ids: [id], flag?: pick|reject|none, rating?: 0-5, label?: string (\"\" clears)}"),
    ("photos.open", "{id}: shows the photo in Develop for the user and waits for it to render"),
    ("photos.export", "{ids?: [id] (default the open photo), format?: jpeg|png|tiff, bit_depth?: 8|16, color_space?: srgb|displayP3|adobeRgb, sharpen?: none|screen|matte|glossy, sharpen_amount?: low|standard|high, metadata?: all|copyright|none, remove_location?: bool, long_edge?, quality?: 1-100 (90), folder? (~ ok, made if missing; default <photo folder>/Exports), name? (one photo)}"),
    ("view", "{mode?: library|develop, tool?: edit|crop|heal|masks, zoom?: \"fit\"|\"100\"|\"2\", at?: [x, y] 0-1, compare?: before|after, select?: [id], rail?: bool}"),
    ("profiles", "list {}; apply {photo?, id or name, amount?: 0-200 (100)}; save {photo?, name, groups?: [group]} and delete {id or name} only when the user asks"),
    ("edit.actions", "command {name, params} (guide schema command.<prefix>); undo, redo; go_to {step}; snapshot.save|restore|delete {name}"),
    ("edit.paste", "paste: {from? (default the open photo), groups?: [look | all | film, profile, treatment, whiteBalance, light, toneCurve, color, colorMixer, colorGrading, effects, vignette, grain, detail, optics, geometry, crop, masks, spots, redEye, lensBlur, calibration], amount?: 1-200 (film's stocks switch at 50), match?: [exposure, wb]}; photo: the targets"),
    ("film", "{physical?: {stock: portra400|gold200|fuji400h|cinestill800t|ektachrome100|trix400, output_mode?: ra4|noritsu|frontier, paper?: auto|endura|premier|crystal|fiber, format?: mm35|mm6x7|mm4x5, film_ev?: -2..3, push_stops?: -2..3, auto_print?: bool, enlarger_ev?: -3..3, paper_grade?: 0.5..1.8, enlarger_cmy?: [c,m,y] -50..50, depth_sculpt?: 0..1, halation?: 0..2, grain?: 0..2, lens_character?: 0..2, tungsten_filter?: bool} | null, negative?, print?, utility? (ids from guide film; null turns it off), gauge?: 16|35|65|120, halation?: {on, amount 0-2, hue 0-1, sat 0-1, radius 1-10, highlights_only}, grain?: {structure: stills|cine, amount 0-1, size 0-4, softness 0-1, defocus 0.5-1, color 0-1, highlights 0-1}, blur?: 0-0.2, dust?: {on, size 1.2-4, softness 0-0.5}}"),
    ("look", "args: {quality?: 30-95 (JPEG), values?: {control: value} and curve? (compare: tried on top of to, saving nothing), detail?: bool (compare: every statistic)}; edge: image long edge (preview 768, sheets fit the count, compare 512); analyze image \"curve\" with scopes [\"curve\"] draws the curve, from a ghost"),
    ("look.mask", "args: {id? or trial? (neither: list masks), component?, overlay?: rubylith|rubylith_bw|on_black|on_white|matte|contour, focus?: mask|frame, format?: png|jpeg, detail?: bool}; without overlay: coverage_pct, bbox, soft_edge_pct; overlay PNG cropped to the mask, <= 512 px"),
    ("look.people", "args: {labels?: bool (numbered overlay)}: people [{id 1-based left to right, bbox}], people_rev"),
    ("look.depth", "args: {points?: [[x, y]] 0-1, map?: bool}: each point's z (0 near-1 far, what depth masks use) and m (metres, omitted for relative depth)"),
    ("look.compare.mask", "image: pair; args: {patch: mask patch (edit.mask), mask? id, channel?: alpha|grade|both, overlay?, focus?, format?}: tries the patch, saving nothing; returns the alpha change and trial \"mT...\""),
    ("edit.mask", "action mask, args: {trial} commits a look compare trial, or a patch {id? (none: new mask), delete?: true, name?, visible?, invert?, source?: {kind: portrait, person?: n|all, people_rev?, target: person|face_skin|body_skin|hair|eyes|eyebrows|lips|teeth|neck|ears|clothes} | {kind: sam3, text?, points?, exclude?, box?, scope?: part|whole|broad} | {kind: depth, lo, hi, feather?}, edge?: {shift?, feather?, refine?: {method: auto|off|guided|vitmatte, amount?}}, values?: {control: value}, components?: [{op: add|subtract|intersect, source, invert?} | {op: set, component, source?, invert?, combine?} | {op: delete, component}]}; one undo step"),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Guide {
    topic: String,
    filter: Option<String>,
}

fn text(t: &str) -> Answer {
    Ok(Output { text: t.to_string(), images: Vec::new(), error: false })
}

pub fn guide(driver: &Driver, cx: &mut AsyncApp, value: Value) -> Answer {
    let p: Guide = args(value)?;
    let filter = p.filter.as_deref().map(str::trim).filter(|f| !f.is_empty());
    let topic = p.topic.as_str();
    match topic {
        "controls" => edit::catalog(driver, cx, json!({"kind": "controls", "filter": filter})),
        "film" => {
            let stocks = edit::catalog(driver, cx, json!({"kind": "stocks", "filter": filter}))?;
            text(&format!("{}\n{}", skill::topic_text("film").unwrap_or_default(), stocks.text))
        }
        "schema" => {
            let wanted = filter.ok_or_else(|| format!("give filter: an operation ({}) or command.<prefix>", operations()))?;
            if let Some(prefix) = wanted.strip_prefix("command") {
                return edit::catalog(driver, cx, json!({"kind": "commands", "filter": prefix.trim_start_matches('.')}));
            }
            let found: Vec<String> = SCHEMAS.iter().filter(|(n, _)| n.starts_with(wanted) || wanted.starts_with(n)).map(|(n, s)| format!("{n}: {s}")).collect();
            if found.is_empty() {
                return Err(format!("no schema for {wanted}; operations: {}, command.<prefix>", operations()));
            }
            text(&found.join("\n"))
        }
        _ => {
            let Some(body) = skill::topic_text(topic) else {
                return Err(format!("no guide on {topic}; topics: {}, controls, schema", skill::topics().collect::<Vec<_>>().join(", ")));
            };
            if filter.is_some() {
                return Err(format!("{topic} is one text; filter narrows controls, film and schema"));
            }
            text(body)
        }
    }
}

fn operations() -> String {
    SCHEMAS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
}
