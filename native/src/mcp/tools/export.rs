use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui_kit::{AppContext, AsyncApp};
use serde::Deserialize;
use serde_json::{Value, json};

use super::app::strip;
use super::{Answer, Output, args};
use crate::ui::driver::Driver;
use crate::ui::export::run::{self, Choices, ColorSpace, Format, MetadataMode, Sharpen, SharpenAmount};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    ids: Option<Vec<String>>,
    format: Option<String>,
    long_edge: Option<u32>,
    quality: Option<u32>,
    bit_depth: Option<u8>,
    color_space: Option<String>,
    sharpen: Option<String>,
    sharpen_amount: Option<String>,
    metadata: Option<String>,
    remove_location: Option<bool>,
    folder: Option<String>,
    name: Option<String>,
}

pub async fn export(driver: &Driver, cx: &mut AsyncApp, value: Value, cancel: Arc<AtomicBool>) -> Answer {
    let p: Export = args(value)?;
    let gone = "Filmlab's window is gone";
    let format = match p.format.as_deref() {
        None | Some("jpeg") => Format::Jpeg,
        Some("png") => Format::Png,
        Some("tiff") => Format::Tiff,
        Some(other) => return Err(format!("unknown format {other}; use jpeg, png or tiff")),
    };
    let color_space = match p.color_space.as_deref() {
        None | Some("srgb") => ColorSpace::Srgb,
        Some("displayP3") => ColorSpace::DisplayP3,
        Some("adobeRgb") => ColorSpace::AdobeRgb,
        Some(other) => return Err(format!("unknown color_space {other}; use srgb, displayP3 or adobeRgb")),
    };
    let sharpen = match p.sharpen.as_deref() {
        None | Some("none") => Sharpen::None,
        Some("screen") => Sharpen::Screen,
        Some("matte") => Sharpen::Matte,
        Some("glossy") => Sharpen::Glossy,
        Some(other) => return Err(format!("unknown sharpen {other}; use none, screen, matte or glossy")),
    };
    let sharpen_amount = match p.sharpen_amount.as_deref() {
        None | Some("standard") => SharpenAmount::Standard,
        Some("low") => SharpenAmount::Low,
        Some("high") => SharpenAmount::High,
        Some(other) => return Err(format!("unknown sharpen_amount {other}; use low, standard or high")),
    };
    let metadata = match p.metadata.as_deref() {
        None | Some("all") => MetadataMode::All,
        Some("copyright") => MetadataMode::Copyright,
        Some("none") => MetadataMode::None,
        Some(other) => return Err(format!("unknown metadata {other}; use all, copyright or none")),
    };
    let choices = Choices {
        format,
        bit_depth: p.bit_depth.unwrap_or(if format == Format::Tiff { 16 } else { 8 }),
        long_edge: p.long_edge,
        quality: p.quality.unwrap_or(90).clamp(1, 100),
        color_space,
        sharpen,
        sharpen_amount,
        metadata,
        remove_location: p.remove_location.unwrap_or(false),
        ..Choices::default()
    };
    let folder = p.folder.map(|f| match f.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map_or_else(|| PathBuf::from(&f), |home| PathBuf::from(home).join(rest)),
        None => PathBuf::from(f),
    });
    let given = p.ids;
    let name = p.name.map(|n| n.trim().trim_end_matches(&['.', ' '][..]).to_string());
    if name.as_deref().is_some_and(|n| n.is_empty() || n.contains('/')) {
        return Err("name is a file name, without folders; folder picks where it goes".into());
    }
    if name.is_some() && given.as_ref().is_some_and(|ids| ids.len() > 1) {
        return Err("name is for exporting one photo; several keep their own names".into());
    }
    let choices_plan = choices.clone();
    let (mut planned, ignores) = driver
        .act(cx, move |a, cx| {
            let ids = match given {
                Some(ids) => ids,
                None => {
                    let open = a.develop.read(cx).photo_id.clone();
                    open.or_else(|| a.selected.clone()).into_iter().collect()
                }
            };
            if ids.is_empty() {
                return Err("no photo is open or selected; give ids".to_string());
            }
            a.develop.update(cx, |d, cx| d.flush(cx));
            let ignores = a.library.read(cx).export_ignore_handle();
            Ok((run::jobs_for(a.library.read(cx), a.develop.read(cx), &ids, &choices_plan), ignores))
        })
        .ok_or(gone)??;
    if planned.len() == 1
        && let Some(stem) = &name
        && let Some((_, Ok(job))) = planned.first_mut()
    {
        job.stem.clone_from(stem);
    }
    let (files, errors) = cx
        .background_spawn(async move {
            let (mut files, mut errors) = (Vec::new(), Vec::new());
            run::run_batch(planned, choices, folder, Some(ignores), cancel, |id, _name, exported| match exported {
                Ok(path) => files.push(path.display().to_string()),
                Err(e) => errors.push(format!("{id}: {e}")),
            });
            (files, errors)
        })
        .await;
    Ok(Output::json(strip(json!({"files": files, "errors": errors}))))
}
