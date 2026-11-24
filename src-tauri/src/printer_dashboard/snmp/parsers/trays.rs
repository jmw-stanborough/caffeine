use std::collections::HashSet;

pub const INPUT_TYPE_OTHER: i64 = 1;
pub const INPUT_TYPE_UNKNOWN: i64 = 2;
pub const INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE: i64 = 3;
pub const INPUT_TYPE_SHEET_FEED_AUTO_NON_REMOVABLE: i64 = 4;
pub const INPUT_TYPE_SHEET_FEED_MANUAL: i64 = 5;
pub const INPUT_TYPE_CONTINUOUS_ROLL: i64 = 6;
pub const INPUT_TYPE_CONTINUOUS_FAN_FOLD: i64 = 7;

pub const INPUT_LEVEL_SOME_REMAINING: i64 = -3;

const SUBUNIT_AVAILABILITY_MASK: i64 = 0x07;
const SUBUNIT_UNAVAILABLE_BROKEN: i64 = 3;
const SUBUNIT_NON_CRITICAL_ALERT: i64 = 8;
const SUBUNIT_CRITICAL_ALERT: i64 = 16;
const SUBUNIT_OFFLINE: i64 = 32;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RawInputTray {
    pub index: Option<i64>,
    pub input_type: Option<i64>,
    pub max_capacity: Option<i64>,
    pub current_level: Option<i64>,
    pub status: Option<i64>,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct PaperOutSignals {
    pub device_out_of_paper: bool,
    pub alert_out_of_paper: bool,
    pub has_corroborating_signal: bool,
    pub empty_alert_tray_indices: HashSet<i64>,
}

impl PaperOutSignals {
    pub fn raw_out_of_paper(&self) -> bool {
        self.device_out_of_paper || self.alert_out_of_paper
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaperOutResolution {
    pub out_of_paper: bool,
    pub tray_paper_evidence: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayPaperState {
    HasPaper,
    Empty { has_alert_status: bool },
    Unavailable,
    Unknown,
}

fn parse_ipp_input_type(raw_type: &str) -> Option<i64> {
    let lower = raw_type.trim().to_ascii_lowercase();
    match lower.as_str() {
        "other" => Some(INPUT_TYPE_OTHER),
        "unknown" => Some(INPUT_TYPE_UNKNOWN),
        "sheetfeedautoremovabletray" => Some(INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE),
        "sheetfeedautononremovabletray" => Some(INPUT_TYPE_SHEET_FEED_AUTO_NON_REMOVABLE),
        "sheetfeedmanual" => Some(INPUT_TYPE_SHEET_FEED_MANUAL),
        "continuousroll" => Some(INPUT_TYPE_CONTINUOUS_ROLL),
        "continuousfanfold" => Some(INPUT_TYPE_CONTINUOUS_FAN_FOLD),
        _ => lower.parse::<i64>().ok(),
    }
}

pub fn parse_ipp_input_tray(raw: &str) -> Option<RawInputTray> {
    let mut tray = RawInputTray::default();
    for segment in raw.split(';') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key_lower = key.trim().to_ascii_lowercase();
        let val_trimmed = val.trim();
        match key_lower.as_str() {
            "type" => tray.input_type = parse_ipp_input_type(val_trimmed),
            "index" => tray.index = val_trimmed.parse::<i64>().ok(),
            "maxcapacity" => tray.max_capacity = val_trimmed.parse::<i64>().ok(),
            "level" => tray.current_level = val_trimmed.parse::<i64>().ok(),
            "status" => tray.status = val_trimmed.parse::<i64>().ok(),
            "name" => {
                if !val_trimmed.is_empty() {
                    tray.name = Some(val_trimmed.to_string());
                }
            }
            _ => {}
        }
    }

    let has_any_field = tray.index.is_some()
        || tray.input_type.is_some()
        || tray.max_capacity.is_some()
        || tray.current_level.is_some()
        || tray.status.is_some()
        || tray.name.is_some()
        || tray.description.is_some();

    has_any_field.then_some(tray)
}

fn is_ignored_tray(tray: &RawInputTray) -> bool {
    if tray.input_type.is_none()
        && tray.max_capacity.is_none()
        && tray.current_level.is_none()
        && tray.status.is_none()
    {
        return true;
    }

    // CUPS and PWG 5100.13 emit a virtual "auto" selector tray with unknown capacity/level.
    let label_lower = tray
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            tray.description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_ascii_lowercase);
    if matches!(
        label_lower.as_deref(),
        Some("auto" | "auto select" | "auto-select" | "automatic" | "auto tray" | "automatic tray")
    ) && tray.max_capacity.unwrap_or(-2) <= 0
    {
        return true;
    }

    // Uninstalled optional paper cassettes report maxCapacity = 0 without active paper presence.
    tray.max_capacity == Some(0)
        && !matches!(
            tray.current_level,
            Some(level) if level > 0 || level == INPUT_LEVEL_SOME_REMAINING
        )
}

fn text_indicates_manual_tray(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let has_phrase = [
        "manual",
        "bypass",
        "multi-purpose",
        "multipurpose",
        "mp tray",
        "mp feeder",
        "hand feed",
        "envelope",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));

    if has_phrase {
        return true;
    }

    // Match "mp"/"mpt" only as whole words so substrings like "empty" do not match.
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| matches!(word, "mp" | "mpt"))
}

fn is_manual_or_bypass_tray(tray: &RawInputTray) -> bool {
    tray.input_type == Some(INPUT_TYPE_SHEET_FEED_MANUAL)
        || tray.name.as_deref().is_some_and(text_indicates_manual_tray)
        || tray
            .description
            .as_deref()
            .is_some_and(text_indicates_manual_tray)
}

fn classify_tray(tray: &RawInputTray, empty_alert_indices: &HashSet<i64>) -> TrayPaperState {
    let (is_broken, has_critical, has_non_critical, is_offline) = match tray.status {
        Some(st) if st >= 0 => (
            (st & SUBUNIT_AVAILABILITY_MASK) == SUBUNIT_UNAVAILABLE_BROKEN,
            (st & SUBUNIT_CRITICAL_ALERT) != 0,
            (st & SUBUNIT_NON_CRITICAL_ALERT) != 0,
            (st & SUBUNIT_OFFLINE) != 0,
        ),
        _ => (false, false, false, false),
    };

    let has_empty_alert = tray
        .index
        .is_some_and(|idx| empty_alert_indices.contains(&idx));
    // Exclude UnavailableOnRequest (1) alone because closed idle bypass trays commonly report status 1.
    let has_alert_status =
        is_broken || has_critical || has_non_critical || is_offline || has_empty_alert;

    match tray.current_level {
        Some(level) if level > 0 || level == INPUT_LEVEL_SOME_REMAINING => {
            if is_broken || is_offline || has_critical {
                TrayPaperState::Unavailable
            } else {
                TrayPaperState::HasPaper
            }
        }
        Some(0) => TrayPaperState::Empty { has_alert_status },
        None | Some(_) => {
            if has_empty_alert {
                TrayPaperState::Empty {
                    has_alert_status: true,
                }
            } else if is_broken || is_offline || has_critical {
                TrayPaperState::Unavailable
            } else {
                TrayPaperState::Unknown
            }
        }
    }
}

pub fn resolve_out_of_paper(
    trays: &[RawInputTray],
    signals: &PaperOutSignals,
) -> PaperOutResolution {
    let physical_trays: Vec<&RawInputTray> =
        trays.iter().filter(|tray| !is_ignored_tray(tray)).collect();

    if physical_trays.is_empty() {
        return PaperOutResolution {
            out_of_paper: signals.raw_out_of_paper(),
            tray_paper_evidence: None,
        };
    }

    let mut auto_total = 0usize;
    let mut auto_has_paper = 0usize;
    let mut auto_empty = 0usize;
    let mut auto_empty_corroborated = 0usize;
    let mut auto_unknown = 0usize;

    let mut manual_has_paper = 0usize;
    let mut manual_empty = 0usize;
    let mut manual_empty_corroborated = 0usize;
    let mut manual_unknown = 0usize;
    let mut manual_indices = HashSet::new();

    for tray in &physical_trays {
        let is_manual = is_manual_or_bypass_tray(tray);
        if is_manual {
            if let Some(idx) = tray.index {
                manual_indices.insert(idx);
            }
        } else {
            auto_total += 1;
        }

        match classify_tray(tray, &signals.empty_alert_tray_indices) {
            TrayPaperState::HasPaper => {
                if is_manual {
                    manual_has_paper += 1;
                } else {
                    auto_has_paper += 1;
                }
            }
            TrayPaperState::Empty { has_alert_status } => {
                if is_manual {
                    manual_empty += 1;
                    if has_alert_status {
                        manual_empty_corroborated += 1;
                    }
                } else {
                    auto_empty += 1;
                    if has_alert_status {
                        auto_empty_corroborated += 1;
                    }
                }
            }
            TrayPaperState::Unknown => {
                if is_manual {
                    manual_unknown += 1;
                } else {
                    auto_unknown += 1;
                }
            }
            TrayPaperState::Unavailable => {}
        }
    }

    // Single-tray printers have no alternate tray, so static -3 stubs must not hide device alerts.
    if physical_trays.len() == 1 {
        if (auto_empty + manual_empty) == 1
            && (signals.has_corroborating_signal
                || (auto_empty_corroborated + manual_empty_corroborated) == 1)
        {
            return PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: Some(true),
            };
        }
        return PaperOutResolution {
            out_of_paper: signals.raw_out_of_paper(),
            tray_paper_evidence: None,
        };
    }

    if auto_has_paper + manual_has_paper > 0 {
        return PaperOutResolution {
            out_of_paper: false,
            tray_paper_evidence: Some(false),
        };
    }

    if auto_empty > 0 {
        if auto_unknown > 0 {
            return PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            };
        }
        let corroborated = signals.raw_out_of_paper()
            || signals.has_corroborating_signal
            || auto_empty_corroborated > 0;
        return PaperOutResolution {
            out_of_paper: corroborated,
            tray_paper_evidence: Some(corroborated),
        };
    }

    if auto_total == 0 && manual_empty > 0 {
        if manual_unknown > 0 {
            return PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            };
        }
        let corroborated = signals.raw_out_of_paper()
            || signals.has_corroborating_signal
            || manual_empty_corroborated > 0;
        return PaperOutResolution {
            out_of_paper: corroborated,
            tray_paper_evidence: Some(corroborated),
        };
    }

    if auto_unknown > 0
        && !signals.device_out_of_paper
        && signals.alert_out_of_paper
        && !signals.empty_alert_tray_indices.is_empty()
        && signals
            .empty_alert_tray_indices
            .iter()
            .all(|idx| manual_indices.contains(idx))
    {
        return PaperOutResolution {
            out_of_paper: false,
            tray_paper_evidence: Some(false),
        };
    }

    PaperOutResolution {
        out_of_paper: signals.raw_out_of_paper(),
        tray_paper_evidence: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tray(
        index: i64,
        input_type: i64,
        max_capacity: i64,
        current_level: i64,
        status: i64,
        name: &str,
    ) -> RawInputTray {
        RawInputTray {
            index: Some(index),
            input_type: Some(input_type),
            max_capacity: Some(max_capacity),
            current_level: Some(current_level),
            status: Some(status),
            name: Some(name.to_string()),
            description: None,
        }
    }

    #[test]
    fn test_mfp_partial_empty_tray_not_out_of_paper() {
        let trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 350, 0, "Tray 2"),
        ];
        let mut signals = PaperOutSignals {
            device_out_of_paper: true,
            alert_out_of_paper: true,
            has_corroborating_signal: true,
            empty_alert_tray_indices: HashSet::from([1]),
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );

        // Binary presence sensor (-3) in Tray 2 also means paper is available.
        let binary_trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 1"),
            tray(
                2,
                INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE,
                500,
                INPUT_LEVEL_SOME_REMAINING,
                0,
                "Tray 2",
            ),
        ];
        signals.empty_alert_tray_indices = HashSet::from([1]);
        assert_eq!(
            resolve_out_of_paper(&binary_trays, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );
    }

    #[test]
    fn test_mfp_all_trays_empty_reports_out_of_paper() {
        let trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_MANUAL, 100, 0, 1, "Bypass Tray"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 1"),
            tray(3, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 2"),
        ];
        let signals = PaperOutSignals {
            device_out_of_paper: true,
            alert_out_of_paper: true,
            has_corroborating_signal: true,
            empty_alert_tray_indices: HashSet::from([2, 3]),
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: Some(true),
            }
        );
    }

    #[test]
    fn test_mfp_bypass_loaded_clears_out_of_paper_when_main_trays_empty() {
        let trays = vec![
            tray(
                1,
                INPUT_TYPE_SHEET_FEED_MANUAL,
                50,
                INPUT_LEVEL_SOME_REMAINING,
                0,
                "Bypass Tray",
            ),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 1"),
        ];
        let signals = PaperOutSignals {
            device_out_of_paper: true,
            alert_out_of_paper: true,
            has_corroborating_signal: true,
            empty_alert_tray_indices: HashSet::from([2]),
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );
    }

    #[test]
    fn test_broken_or_pulled_out_tray_with_empty_other_tray() {
        // Tray 1 pulled open (-2 + UnavailableBroken+CriticalAlert = 19), Tray 2 empty.
        let trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, -2, 19, "Tray 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 2"),
        ];
        let signals = PaperOutSignals {
            device_out_of_paper: true,
            has_corroborating_signal: true,
            ..Default::default()
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: Some(true),
            }
        );

        // If Tray 1 is healthy/unknown (-2, status 0) while Tray 2 is empty, printer still has a usable tray.
        let healthy_unknown_trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, -2, 0, "Tray 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 2"),
        ];
        assert_eq!(
            resolve_out_of_paper(&healthy_unknown_trays, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );
    }

    #[test]
    fn test_uncorroborated_zero_levels_do_not_false_positive() {
        // Buggy firmware permanently reports level=0, status=0 with no alert/HR error signals.
        let trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 250, 0, 0, "Tray 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 0, "Tray 2"),
        ];
        let signals = PaperOutSignals::default();

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );
    }

    #[test]
    fn test_virtual_auto_and_uninstalled_optional_trays_are_ignored() {
        let trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, -2, -2, 0, "auto"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 1"),
            tray(3, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 2"),
            tray(4, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 0, -2, 3, "Optional Tray 3"),
        ];
        let signals = PaperOutSignals {
            alert_out_of_paper: true,
            has_corroborating_signal: true,
            empty_alert_tray_indices: HashSet::from([2, 3]),
            ..Default::default()
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: Some(true),
            }
        );
    }

    #[test]
    fn test_single_tray_static_minus_three_still_respects_device_out_of_paper() {
        let trays = vec![tray(
            1,
            INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE,
            250,
            INPUT_LEVEL_SOME_REMAINING,
            0,
            "Tray 1",
        )];
        let signals = PaperOutSignals {
            device_out_of_paper: true,
            has_corroborating_signal: true,
            ..Default::default()
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: None,
            }
        );
    }

    #[test]
    fn test_manual_tray_name_word_boundary_does_not_match_empty() {
        let empty_named_auto = RawInputTray {
            index: Some(2),
            input_type: Some(INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE),
            max_capacity: Some(500),
            current_level: Some(0),
            status: Some(16),
            name: Some("Tray 2 Empty".to_string()),
            description: Some("Tray 2 Empty".to_string()),
        };
        assert!(!is_manual_or_bypass_tray(&empty_named_auto));

        let mpt_tray = RawInputTray {
            index: Some(1),
            input_type: Some(INPUT_TYPE_OTHER),
            max_capacity: Some(100),
            current_level: Some(0),
            status: Some(1),
            name: Some("Tray 1 (MPT)".to_string()),
            description: None,
        };
        assert!(is_manual_or_bypass_tray(&mpt_tray));
    }

    #[test]
    fn test_manual_tray_alert_only_while_auto_unknown_clears_out_of_paper() {
        let trays = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_MANUAL, 100, -2, 1, "Manual Feed"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, -2, 0, "Tray 1"),
        ];
        let signals = PaperOutSignals {
            device_out_of_paper: false,
            alert_out_of_paper: true,
            has_corroborating_signal: true,
            empty_alert_tray_indices: HashSet::from([1]),
        };

        assert_eq!(
            resolve_out_of_paper(&trays, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );
    }

    #[test]
    fn test_parse_ipp_input_tray() {
        let parsed = parse_ipp_input_tray(
            "type=sheetFeedAutoRemovableTray;mediafeed=21590;mediaxfeed=27940;maxcapacity=500;level=0;status=16;name=Tray 2;index=2;",
        )
        .expect("should parse valid PWG 5100.13 string");

        assert_eq!(parsed.input_type, Some(INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE));
        assert_eq!(parsed.max_capacity, Some(500));
        assert_eq!(parsed.current_level, Some(0));
        assert_eq!(parsed.status, Some(16));
        assert_eq!(parsed.name.as_deref(), Some("Tray 2"));
        assert_eq!(parsed.index, Some(2));

        let manual = parse_ipp_input_tray("type=sheetFeedManual;maxcapacity=1;level=-2;status=0;name=manual;")
            .expect("should parse manual tray");
        assert_eq!(manual.input_type, Some(INPUT_TYPE_SHEET_FEED_MANUAL));
        assert_eq!(manual.current_level, Some(-2));

        assert_eq!(parse_ipp_input_tray("   ;  "), None);
    }

    #[test]
    fn test_multi_manual_trays_and_broken_tray_with_paper_count() {
        let multi_manual_partial = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_MANUAL, 100, 0, 16, "Manual Feed 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_MANUAL, 100, -2, 0, "Manual Feed 2"),
        ];
        let signals = PaperOutSignals {
            alert_out_of_paper: true,
            has_corroborating_signal: true,
            empty_alert_tray_indices: HashSet::from([1]),
            ..Default::default()
        };
        assert_eq!(
            resolve_out_of_paper(&multi_manual_partial, &signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );

        let multi_manual_all_empty = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_MANUAL, 100, 0, 16, "Manual Feed 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_MANUAL, 100, 0, 16, "Manual Feed 2"),
        ];
        assert_eq!(
            resolve_out_of_paper(&multi_manual_all_empty, &signals),
            PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: Some(true),
            }
        );

        // Even if a tray reports level > 0, UnavailableBroken/Offline/CriticalAlert excludes it as usable.
        let trays_broken_with_level = vec![
            tray(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 200, 19, "Tray 1"),
            tray(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 2"),
        ];
        assert_eq!(
            resolve_out_of_paper(&trays_broken_with_level, &signals),
            PaperOutResolution {
                out_of_paper: true,
                tray_paper_evidence: Some(true),
            }
        );
    }
}
