use std::time::Duration;

use super::Step;
use super::marks::Replay;

pub const HISTORY_CAP: usize = 200;
const COALESCE: Duration = Duration::from_millis(900);

pub fn record(history: &mut Vec<Step>, cursor: &mut usize, mut step: Step, section_of: impl Fn(&str) -> Option<&'static str>) {
    let appending = *cursor + 1 == history.len();
    history.truncate(*cursor + 1);
    let by_agent = step.key.starts_with("agent.");
    let section = section_of(&step.key).filter(|_| appending && history.len() > 1 && !by_agent);
    if let Some(last) = history.last() {
        let same_run = section.is_some() && section_of(&last.key) == section;
        if same_run || (last.key == step.key && step.at.duration_since(last.at) < COALESCE) {
            if last.key != step.key
                && let Some(title) = section
            {
                step.label = title.to_string();
            }
            history.pop();
        }
    }
    history.push(step);
    *cursor = history.len() - 1;
}

pub fn cap(history: &mut Vec<Step>, cursor: &mut usize, replay: &mut Replay) -> usize {
    let over = history.len().saturating_sub(HISTORY_CAP);
    if over > 0 {
        replay.forget_first(history, over);
        history.drain(..over);
        *cursor = cursor.saturating_sub(over);
    }
    over
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use filmlab_engine::core::DevelopSettings;

    use super::*;
    use crate::develop::marks::{Marks, flatten};
    use crate::settings::Settings;

    fn light(key: &str) -> Option<&'static str> {
        key.starts_with("light.").then_some("Light")
    }

    fn step(label: &str, key: &str, exposure: f64, at: Instant) -> Step {
        let mut settings = Settings::from(DevelopSettings::default());
        settings.edit().light.exposure = exposure;
        Step { label: label.into(), key: key.into(), settings, film: None, at }
    }

    fn opened(at: Instant) -> (Vec<Step>, usize) {
        (vec![step("Opened", "open", 0.0, at)], 0)
    }

    fn marks_at_end(history: &[Step], replay: &mut Replay) -> Marks {
        replay.at(history, history.len() - 1, None).map(|(_, marks)| marks).unwrap_or_default()
    }

    #[test]
    fn a_slider_drag_is_one_step() {
        let t0 = Instant::now();
        let (mut history, mut cursor) = opened(t0);
        for tick in 1..=60 {
            let at = t0 + Duration::from_millis(16 * tick);
            record(&mut history, &mut cursor, step("Exposure", "light.exposure", tick as f64 / 60.0, at), light);
        }
        assert_eq!(history.len(), 2);
        assert_eq!(cursor, 1);
        assert!((history[1].settings.light.exposure - 1.0).abs() < 1e-9);
    }

    #[test]
    fn sliders_in_one_section_are_one_step_named_for_it() {
        let t0 = Instant::now();
        let (mut history, mut cursor) = opened(t0);
        record(&mut history, &mut cursor, step("Exposure", "light.exposure", 0.5, t0), light);
        record(&mut history, &mut cursor, step("Contrast", "light.contrast", 0.5, t0 + Duration::from_secs(5)), light);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].label, "Light");
    }

    #[test]
    fn an_agent_change_is_never_folded_into_a_section() {
        let t0 = Instant::now();
        let (mut history, mut cursor) = opened(t0);
        record(&mut history, &mut cursor, step("Exposure", "light.exposure", 0.5, t0), light);
        record(&mut history, &mut cursor, step("Agent", "agent.light.exposure", 0.7, t0 + Duration::from_secs(5)), light);
        assert_eq!(history.len(), 3);
    }

    #[test]
    fn an_edit_after_undo_replaces_the_steps_undone() {
        let t0 = Instant::now();
        let (mut history, mut cursor) = opened(t0);
        record(&mut history, &mut cursor, step("A", "a", 0.1, t0 + Duration::from_secs(1)), light);
        record(&mut history, &mut cursor, step("B", "b", 0.2, t0 + Duration::from_secs(2)), light);
        cursor = 1;
        record(&mut history, &mut cursor, step("C", "c", 0.3, t0 + Duration::from_secs(3)), light);
        assert_eq!(history.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), vec!["Opened", "A", "C"]);
        assert_eq!(cursor, 2);
    }

    #[test]
    fn history_keeps_the_latest_steps_and_their_marks() {
        let t0 = Instant::now();
        let (mut history, mut cursor) = opened(t0);
        let mut replay = Replay::default();
        let mut uncapped = history.clone();
        let mut uncapped_cursor = 0;
        let mut settings = history[0].settings.clone();
        for i in 1..=(HISTORY_CAP + 50) {
            let by_agent = i == 5;
            if by_agent {
                settings.edit().light.contrast = 30.0;
            } else {
                settings.edit().light.exposure = i as f64 / 1000.0;
            }
            let key = if by_agent { "agent.light.contrast".to_string() } else { format!("step{i}") };
            let at = t0 + Duration::from_secs(i as u64);
            let made = Step { label: format!("Step {i}"), key, settings: settings.clone(), film: None, at };
            record(&mut uncapped, &mut uncapped_cursor, made.clone(), light);
            record(&mut history, &mut cursor, made, light);
            let flat = Arc::new(flatten(&history[cursor].settings, None));
            let _ = replay.at(&history, cursor, Some(flat));
            let dropped = cap(&mut history, &mut cursor, &mut replay);
            assert_eq!(dropped, usize::from(i >= HISTORY_CAP));
        }
        assert_eq!(history.len(), HISTORY_CAP);
        assert_eq!(cursor, HISTORY_CAP - 1);
        assert_eq!(history.last().map(|s| s.label.as_str()), Some(format!("Step {}", HISTORY_CAP + 50).as_str()));
        let expected = marks_at_end(&uncapped, &mut Replay::default());
        assert!(expected.contains_key("light.contrast"));
        assert_eq!(marks_at_end(&history, &mut replay), expected);
    }
}
