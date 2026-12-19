use std::collections::HashMap;
use std::ops::Range;

use super::browse::{BrowseFilter, Filter, Sort};
use crate::library::{Library, PhotoRecord};

pub const GRID_STEPS: [f32; 4] = [96.0, 136.0, 200.0, 280.0];
pub const CAPTION_GAP: f32 = 6.0;
pub const CAPTION: f32 = 14.0;
pub const GAP_X: f32 = 6.0;
pub const GAP_Y: f32 = 14.0;
pub const HEADER_GAP: f32 = 14.0;
pub const SECTION_END: f32 = 28.0;
pub const PAD_X: f32 = 16.0;
pub const PAD_TOP: f32 = 8.0;
const DEFAULT_ASPECT: f32 = 1.5;
const HEADER_GUESS: f32 = 24.0;
const INDEXING: &str = "indexing";
const UNDATED: &str = "undated";

pub fn tile_height(row_height: f32) -> f32 {
    row_height + CAPTION_GAP + CAPTION
}

fn row_pitch(row_height: f32) -> f32 {
    tile_height(row_height) + GAP_Y
}

pub struct Tile {
    pub id: String,
    pub index: usize,
    pub width: f32,
    time: String,
}

pub struct Day {
    pub key: String,
    pub label: String,
    pub tiles: Vec<Tile>,
}

pub struct Section<'a> {
    pub day: &'a Day,
    pub top: f32,
    pub height: f32,
    pub rows: &'a [Range<usize>],
    pub row_height: f32,
}

struct Grouping {
    revision: u64,
    filter: BrowseFilter,
    sort: Sort,
    row_height: f32,
    days: Vec<Day>,
}

struct Flow {
    width: f32,
    rows: Vec<Vec<Range<usize>>>,
}

#[derive(Default)]
pub struct Grid {
    grouping: Option<Grouping>,
    flow: Option<Flow>,
    header: Option<f32>,
}

fn day_key(record: &PhotoRecord) -> String {
    let Some(probed) = &record.probed else { return INDEXING.into() };
    probed.facts["captured"].as_str().and_then(|c| c.get(0..10)).map(String::from).unwrap_or_else(|| UNDATED.into())
}

fn weekday(y: i64, m: i64, d: i64) -> usize {
    let (y, m) = if m < 3 { (y - 1, m + 12) } else { (y, m) };
    ((d + (13 * (m + 1)) / 5 + y + y / 4 - y / 100 + y / 400 + 6) % 7) as usize
}

pub fn day_label(key: &str) -> String {
    match key {
        INDEXING => return "Indexing".into(),
        UNDATED => return "Undated".into(),
        _ => {}
    }
    let parts: Vec<i64> = key.split('-').filter_map(|p| p.parse().ok()).collect();
    let [y, m, d] = parts[..] else { return key.into() };
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{}, {} {d}", DAYS[weekday(y, m, d)], MONTHS[(m.clamp(1, 12) - 1) as usize])
}

pub fn passes(filter: Filter, record: &PhotoRecord) -> bool {
    let flag = record.state.as_ref().map(|s| s.flag.as_str()).unwrap_or("none");
    match filter {
        Filter::All => true,
        Filter::Picks => flag == "pick",
        Filter::Rejected => flag == "reject",
    }
}

pub fn stock_name(record: &PhotoRecord) -> Option<String> {
    let film = record.state.as_ref()?.film()?;
    if !film.is_on() {
        return None;
    }
    if let Some(p) = film.physical {
        return Some(format!("{:?}", p.stock));
    }
    film.negative
        .as_deref()
        .map(|id| id.rsplit('/').next().unwrap_or(id).to_string())
}

pub fn passes_all(filter: &BrowseFilter, record: &PhotoRecord) -> bool {
    if !passes(filter.flag, record) {
        return false;
    }
    let rating = record.state.as_ref().map_or(0, |s| s.rating);
    if rating < filter.min_rating {
        return false;
    }
    if let Some(wanted_label) = &filter.label {
        let actual = record.state.as_ref().and_then(|s| s.label.as_deref());
        if actual != Some(wanted_label.as_str()) {
            return false;
        }
    }
    if let Some(want_edited) = filter.edited
        && record.is_edited() != want_edited
    {
        return false;
    }
    if let Some(wanted_stock) = &filter.stock
        && stock_name(record).as_deref() != Some(wanted_stock.as_str())
    {
        return false;
    }
    let meta = record.probed.as_ref().map(|p| &p.facts["meta"]);
    if let Some(wanted_cam) = &filter.camera
        && meta.and_then(|m| m["camera"].as_str()) != Some(wanted_cam.as_str())
    {
        return false;
    }
    if let Some(wanted_lens) = &filter.lens
        && meta.and_then(|m| m["lens"].as_str()) != Some(wanted_lens.as_str())
    {
        return false;
    }
    let q = filter.query.trim().to_lowercase();
    if !q.is_empty() {
        let matches_name = record.file.id.to_lowercase().contains(&q);
        let matches_cam = meta.and_then(|m| m["camera"].as_str()).is_some_and(|c| c.to_lowercase().contains(&q));
        let matches_lens = meta.and_then(|m| m["lens"].as_str()).is_some_and(|l| l.to_lowercase().contains(&q));
        let matches_stock = stock_name(record).is_some_and(|s| s.to_lowercase().contains(&q));
        let matches_date = record.probed.as_ref().and_then(|p| p.facts["captured"].as_str()).is_some_and(|d| d.to_lowercase().contains(&q));
        if !(matches_name || matches_cam || matches_lens || matches_stock || matches_date) {
            return false;
        }
    }
    true
}

fn group(photos: &[PhotoRecord], filter: &BrowseFilter, sort: Sort, row_height: f32) -> Vec<Day> {
    let mut days: Vec<Day> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for (index, record) in photos.iter().enumerate() {
        if !passes_all(filter, record) {
            continue;
        }
        let facts = record.probed.as_ref().map(|p| &p.facts);
        let aspect = facts.and_then(|f| Some(f["width"].as_f64()? as f32 / f["height"].as_f64().filter(|h| *h > 0.0)? as f32)).unwrap_or(DEFAULT_ASPECT);
        let time = facts.and_then(|f| f["captured"].as_str()).and_then(|c| c.get(11..)).unwrap_or_default().to_string();
        let tile = Tile { id: record.file.id.clone(), index: index + 1, width: (row_height * aspect).round(), time };
        let key = day_key(record);
        match by_key.get(&key) {
            Some(at) => days[*at].tiles.push(tile),
            None => {
                by_key.insert(key.clone(), days.len());
                days.push(Day { label: day_label(&key), key, tiles: vec![tile] });
            }
        }
    }
    let rank = |k: &str| u8::from(k == INDEXING || k == UNDATED);
    days.sort_by(|a, b| rank(&a.key).cmp(&rank(&b.key)).then_with(|| if sort == Sort::Oldest { a.key.cmp(&b.key) } else { b.key.cmp(&a.key) }));
    for day in &mut days {
        day.tiles.sort_by(|a, b| match sort {
            Sort::Name => photos[a.index - 1].file.name.cmp(&photos[b.index - 1].file.name),
            Sort::Rating => {
                let ra = photos[a.index - 1].state.as_ref().map_or(0, |s| s.rating);
                let rb = photos[b.index - 1].state.as_ref().map_or(0, |s| s.rating);
                rb.cmp(&ra).then_with(|| a.time.cmp(&b.time)).then(a.index.cmp(&b.index))
            }
            Sort::Edited => {
                let ma = photos[a.index - 1].file.modified;
                let mb = photos[b.index - 1].file.modified;
                mb.cmp(&ma).then(a.index.cmp(&b.index))
            }
            Sort::Newest | Sort::Oldest => a.time.cmp(&b.time).then(a.index.cmp(&b.index)),
        });
    }
    days
}

fn rows_of(tiles: &[Tile], width: f32) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut line) = (0, 0.0);
    for (at, tile) in tiles.iter().enumerate() {
        let next = if at == start { tile.width } else { line + GAP_X + tile.width };
        if at > start && next > width {
            rows.push(start..at);
            (start, line) = (at, tile.width);
        } else {
            line = next;
        }
    }
    if start < tiles.len() {
        rows.push(start..tiles.len());
    }
    rows
}

fn rows_height(rows: usize, row_height: f32) -> f32 {
    rows as f32 * row_pitch(row_height) - GAP_Y
}

pub fn row_top(row: usize, row_height: f32) -> f32 {
    row as f32 * row_pitch(row_height)
}

impl Grid {
    pub fn regroup(&mut self, library: &Library, filter: &BrowseFilter, sort: Sort, row_height: f32) -> bool {
        let revision = library.structure_revision();
        if self
            .grouping
            .as_ref()
            .is_some_and(|g| g.revision == revision && &g.filter == filter && g.sort == sort && (g.row_height - row_height).abs() < 0.1)
        {
            return false;
        }
        self.grouping = Some(Grouping { revision, filter: filter.clone(), sort, row_height, days: group(&library.photos, filter, sort, row_height) });
        self.flow = None;
        true
    }

    pub fn row_height(&self) -> f32 {
        self.grouping.as_ref().map_or(GRID_STEPS[1], |g| g.row_height)
    }

    pub fn days(&self) -> &[Day] {
        self.grouping.as_ref().map_or(&[], |g| &g.days)
    }

    pub fn order(&self) -> Vec<String> {
        self.days().iter().flat_map(|d| d.tiles.iter().map(|t| t.id.clone())).collect()
    }

    pub fn reflow(&mut self, width: f32) {
        if self.flow.as_ref().is_some_and(|f| f.width == width) {
            return;
        }
        let rows = self.days().iter().map(|d| rows_of(&d.tiles, width)).collect();
        self.flow = Some(Flow { width, rows });
    }

    pub fn header(&self) -> f32 {
        self.header.unwrap_or(HEADER_GUESS)
    }

    pub fn header_known(&self) -> bool {
        self.header.is_some()
    }

    pub fn measured(&mut self, section_height: f32, rows: usize) -> bool {
        let rh = self.row_height();
        let header = section_height - HEADER_GAP - rows_height(rows, rh) - SECTION_END;
        let changed = header > 0.0 && self.header.is_none_or(|known| (known - header).abs() > 0.25);
        if changed {
            self.header = Some(header);
        }
        changed
    }

    pub fn sections(&self) -> Vec<Section<'_>> {
        let Some(flow) = &self.flow else { return Vec::new() };
        let header = self.header();
        let rh = self.row_height();
        let mut top = PAD_TOP;
        self.days()
            .iter()
            .zip(&flow.rows)
            .map(|(day, rows)| {
                let height = header + HEADER_GAP + rows_height(rows.len(), rh) + SECTION_END;
                let section = Section { day, top, height, rows, row_height: rh };
                top += height;
                section
            })
            .collect()
    }

    pub fn places(&self) -> HashMap<&str, (f32, f32)> {
        let mut places = HashMap::new();
        let rh = self.row_height();
        for section in self.sections() {
            let rows_top = section.top + self.header() + HEADER_GAP;
            for (row, range) in section.rows.iter().enumerate() {
                let mut x = 0.0;
                for tile in &section.day.tiles[range.clone()] {
                    places.insert(tile.id.as_str(), (rows_top + row_top(row, rh), x + tile.width / 2.0));
                    x += tile.width + GAP_X;
                }
            }
        }
        places
    }
}

impl Section<'_> {
    pub fn rows_top(&self, header: f32) -> f32 {
        self.top + header + HEADER_GAP
    }

    pub fn rows_height(&self) -> f32 {
        rows_height(self.rows.len(), self.row_height)
    }

    pub fn rows_within(&self, header: f32, from: f32, to: f32) -> Range<usize> {
        let top = self.rows_top(header);
        let pitch = row_pitch(self.row_height);
        let first = ((from - top) / pitch).floor().max(0.0) as usize;
        let last = (((to - top) / pitch).ceil().max(0.0) as usize).min(self.rows.len());
        first.min(last)..last
    }
}
