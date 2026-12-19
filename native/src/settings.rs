use std::ops::Deref;
use std::sync::Arc;

use filmlab_engine::core::{self, DevelopSettings};
use lightcraft_develop::MaskShape;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::film::FilmSettings;

/// A photo's develop settings, shared rather than copied between the edit, its history, its renders and its saves.
/// They are written out as LightCraft's JSON only where they leave the app: sidecars, MCP and the clipboard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Settings(Arc<DevelopSettings>);

impl Deref for Settings {
    type Target = DevelopSettings;

    fn deref(&self) -> &DevelopSettings {
        &self.0
    }
}

impl From<DevelopSettings> for Settings {
    fn from(settings: DevelopSettings) -> Settings {
        Settings(Arc::new(settings))
    }
}

impl From<Arc<DevelopSettings>> for Settings {
    fn from(settings: Arc<DevelopSettings>) -> Settings {
        Settings(settings)
    }
}

impl Settings {
    /// Settings given as JSON, failing with the engine's own words for settings it can't read.
    pub fn parse(value: &Value) -> Result<Settings, String> {
        serde_json::from_str(&value.to_string()).map_err(|e| e.to_string())
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(&self.0).unwrap_or_default()
    }

    pub fn json(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_default()
    }

    pub fn needs_depth(&self, film: Option<&FilmSettings>) -> bool {
        film.and_then(FilmSettings::active_physical).is_some_and(|p| p.depth_sculpt > 0.0) || core::has_depth_range(self)
    }

    pub fn needs_semantics(&self, film: Option<&FilmSettings>) -> bool {
        film.and_then(FilmSettings::active_physical).is_some_and(|p| p.auto_print || p.depth_sculpt > 0.0)
            || self.masks.iter().filter(|mask| mask.visible).any(|mask| {
                mask.components.iter().any(|part| {
                    matches!(part.shape, MaskShape::Sky | MaskShape::Subject | MaskShape::Background | MaskShape::People { .. })
                })
            })
    }

    /// The settings to change, copied first when anything else shares them.
    pub fn edit(&mut self) -> &mut DevelopSettings {
        Arc::make_mut(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::film::PhysicalRequest;
    use serde_json::json;

    #[test]
    fn manual_prints_skip_scene_analysis_until_an_active_control_needs_it() {
        let settings = Settings::from(DevelopSettings::default());
        let film = |auto_print, depth_sculpt| FilmSettings {
            physical: Some(PhysicalRequest { auto_print, depth_sculpt, ..PhysicalRequest::default() }),
            ..FilmSettings::default()
        };
        let manual = film(false, 0.0);
        let metered = film(true, 0.0);
        let sculpted = film(false, 0.5);
        assert!(!settings.needs_semantics(Some(&manual)));
        assert!(!settings.needs_depth(Some(&manual)));
        assert!(settings.needs_semantics(Some(&metered)));
        assert!(!settings.needs_depth(Some(&metered)));
        assert!(settings.needs_depth(Some(&sculpted)));
        assert!(settings.needs_semantics(Some(&sculpted)));
        let off = FilmSettings { bypass: true, ..sculpted };
        assert!(!settings.needs_semantics(Some(&off)));
        assert!(!settings.needs_depth(Some(&off)));
    }

    #[test]
    fn a_visible_selection_can_need_scene_data_even_with_film_off() {
        let mut settings = Settings::parse(&json!({"masks": [
            {"id": 1, "components": [{"shape": {"kind": "subject"}}]},
            {"id": 2, "components": [{"shape": {"kind": "depthRange", "lo": 0.0, "hi": 0.5, "feather": 0.1}}]}
        ]})).unwrap();
        assert!(settings.needs_semantics(None));
        assert!(settings.needs_depth(None));
        settings.edit().masks[0].visible = false;
        assert!(!settings.needs_semantics(None));
        assert!(settings.needs_depth(None));
        settings.edit().masks[1].visible = false;
        assert!(!settings.needs_depth(None));
    }
}
