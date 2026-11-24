use super::PrinterPollDetails;
use super::ber::{
    PDU_GET_NEXT_REQUEST, PDU_GET_REQUEST, SnmpSession, snmp_request, snmp_request_raw,
    snmp_walk_columns,
};
use super::oids::*;
use super::parsers::*;
use crate::printer_dashboard::types::TonerSupply;
use std::collections::BTreeMap;

const MAX_SUPPLY_WALK_STEPS: usize = 16;
const MAX_COLORANT_WALK_STEPS: usize = 8;
const MAX_ALERT_WALK_STEPS: usize = 16;
const MAX_MEDIA_PATH_WALK_STEPS: usize = 8;
const MAX_INPUT_WALK_STEPS: usize = 16;

pub fn format_console_lines(lines: &[String]) -> Option<String> {
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("; "))
    }
}

pub async fn poll_general_info(
    session: &SnmpSession<'_>,
    req_id: &mut i32,
    details: &mut PrinterPollDetails,
    paper_signals: &mut PaperOutSignals,
) -> Option<BTreeMap<String, u8>> {
    let mut general_oids: Vec<Vec<u32>> = [
        OID_HR_DEVICE_DESCR,
        OID_HR_DEVICE_STATUS,
        OID_PRT_GENERAL_PRINTER_NAME,
        OID_PRT_GENERAL_SERIAL_NUMBER,
        OID_PRT_MARKER_LIFE_COUNT,
        OID_PRT_MARKER_PROCESS_COLORANTS,
        OID_HR_PRINTER_STATUS,
        OID_HR_PRINTER_ERROR_STATE,
        OID_PRT_CONSOLE_LINE_1,
        OID_PRT_CONSOLE_LINE_2,
        OID_SYS_DESCR,
        OID_SYS_LOCATION,
        OID_BROTHER_MAINTENANCE,
        OID_PRT_INPUT_VENDOR_NAME,
        OID_ENT_PHYSICAL_MFG_NAME,
    ]
    .into_iter()
    .map(|oid| oid.to_vec())
    .collect();

    let resp = loop {
        if general_oids.is_empty() {
            return None;
        }
        let pdu = snmp_request_raw(
            session,
            *req_id,
            PDU_GET_REQUEST,
            &general_oids,
        )
        .await?;
        *req_id += 1;

        if pdu.error_status == 0 {
            break pdu.varbinds;
        }

        // Under RFC 1157 SNMPv1, an unsupported MIB variable rejects the batch with noSuchName (2).
        if pdu.error_status == 2
            && pdu.error_index >= 1
            && (pdu.error_index as usize) <= general_oids.len()
        {
            general_oids.remove((pdu.error_index as usize) - 1);
        } else {
            return None;
        }
    };

    let mut hr_device_descr = None;
    let mut prt_general_name = None;
    let mut sys_descr = None;
    let mut vendor_oid_name = None;
    let mut hr_device_status = None;
    let mut hr_printer_status = None;
    let mut hr_error_bytes: Option<Vec<u8>> = None;
    let mut console_lines: Vec<String> = Vec::new();
    let mut brother_toner_pcts = BTreeMap::<String, u8>::new();

    for (oid, val) in resp {
        let Some(v) = val else { continue };
        let oid_slice = oid.as_slice();

        if oid_slice == OID_HR_DEVICE_DESCR {
            hr_device_descr = v.as_str().filter(|s| !s.is_empty());
        } else if oid_slice == OID_HR_DEVICE_STATUS {
            hr_device_status = v.as_i64();
        } else if oid_slice == OID_PRT_GENERAL_PRINTER_NAME {
            prt_general_name = v.as_str().filter(|s| !s.is_empty());
        } else if oid_slice == OID_PRT_GENERAL_SERIAL_NUMBER {
            details.serial_number = v.as_str().filter(|s| !s.is_empty());
        } else if oid_slice == OID_PRT_MARKER_LIFE_COUNT {
            details.page_count = v.as_i64().filter(|&c| c >= 0).map(|c| c as u64);
        } else if oid_slice == OID_PRT_MARKER_PROCESS_COLORANTS {
            if let Some(c) = v.as_i64() {
                if c > 1 {
                    details.is_color = Some(true);
                } else if c == 1 {
                    details.is_color = Some(false);
                }
            }
        } else if oid_slice == OID_HR_PRINTER_STATUS {
            if let Some(st) = v.as_i64() {
                hr_printer_status = Some(st);
                let state_str = if st == HR_PRINTER_STATUS_PRINTING {
                    "Printing"
                } else {
                    "Idle"
                };
                details.printer_state = Some(state_str.to_string());
            }
        } else if oid_slice == OID_HR_PRINTER_ERROR_STATE {
            hr_error_bytes = v.as_bytes().map(|b| b.to_vec());
        } else if oid_slice == OID_PRT_CONSOLE_LINE_1 || oid_slice == OID_PRT_CONSOLE_LINE_2 {
            if let Some(s) = v.as_str().filter(|s| !s.is_empty())
                && !console_lines.contains(&s)
            {
                console_lines.push(s);
            }
        } else if oid_slice == OID_SYS_DESCR {
            sys_descr = v.as_str().filter(|s| !s.is_empty());
        } else if oid_slice == OID_SYS_LOCATION {
            details.detected_location = v.as_str().filter(|s| !s.is_empty());
        } else if oid_slice == OID_BROTHER_MAINTENANCE {
            if let Some(bytes) = v.as_bytes() {
                brother_toner_pcts = parse_brother_maintenance_bytes(bytes);
            }
        } else if (oid_slice == OID_PRT_INPUT_VENDOR_NAME
            || oid_slice == OID_ENT_PHYSICAL_MFG_NAME)
            && vendor_oid_name.is_none()
        {
            vendor_oid_name = v.as_str().filter(|s| !s.is_empty());
        }
    }

    if let Some(joined) = format_console_lines(&console_lines) {
        if is_paper_jam_text(&joined) {
            details.paper_jam = true;
        }
        if is_out_of_paper_text(&joined) {
            paper_signals.device_out_of_paper = true;
            paper_signals.has_corroborating_signal = true;
        }
        details.status_message = Some(joined);
    }

    if let Some(ref err_bytes) = hr_error_bytes {
        let (jam, no_paper) =
            parse_hr_error_state(err_bytes, hr_device_status, hr_printer_status);
        details.paper_jam |= jam;
        if no_paper {
            paper_signals.device_out_of_paper = true;
            paper_signals.has_corroborating_signal = true;
        }
        if has_hr_input_tray_empty(err_bytes) {
            paper_signals.has_corroborating_signal = true;
        }
    }

    details.detected_make = hr_device_descr
        .as_deref()
        .and_then(extract_printer_make)
        .or_else(|| sys_descr.as_deref().and_then(extract_printer_make))
        .or_else(|| vendor_oid_name.as_deref().and_then(clean_vendor_name));

    details.detected_model = hr_device_descr
        .or_else(|| {
            sys_descr.map(|s| {
                s.split([';', ',', '\n'])
                    .next()
                    .unwrap_or(&s)
                    .trim()
                    .to_string()
            })
        })
        .or(prt_general_name);

    Some(brother_toner_pcts)
}

pub async fn poll_colorants(
    session: &SnmpSession<'_>,
    req_id: &mut i32,
) -> BTreeMap<u32, String> {
    let mut colorant_oid = vec![OID_PRT_MARKER_COLORANT_VALUE.to_vec()];
    let mut colorants = BTreeMap::new();

    for _ in 0..MAX_COLORANT_WALK_STEPS {
        let Some(c_resp) =
            snmp_request(session, *req_id, PDU_GET_NEXT_REQUEST, &colorant_oid).await
        else {
            break;
        };
        *req_id += 1;

        let Some((ret_oid, Some(val))) = c_resp.into_iter().next() else {
            break;
        };
        if ret_oid.len() > OID_PRT_MARKER_COLORANT_VALUE.len()
            && ret_oid.starts_with(OID_PRT_MARKER_COLORANT_VALUE)
        {
            if let Some(&last_idx) = ret_oid.last()
                && let Some(s) = val.as_str()
            {
                colorants.insert(last_idx, s);
            }
            colorant_oid = vec![ret_oid];
        } else {
            break;
        }
    }

    colorants
}

fn supply_has_toner(supply: &TonerSupply) -> bool {
    supply.percent.is_some_and(|p| p > 0)
        || supply.level == SUPPLY_LEVEL_SOME_REMAINING
        || supply.level > 0
}

// Brother printers report both standard and high-yield slots under identical descriptions;
// an uninstalled slot reports 0 level while the installed cartridge reports available (-3) or a percentage.
fn should_replace_supply(candidate: &TonerSupply, current: &TonerSupply) -> bool {
    let candidate_has_toner = supply_has_toner(candidate);
    let current_has_toner = supply_has_toner(current);

    if candidate_has_toner && !current_has_toner {
        return true;
    }
    if !candidate_has_toner && current_has_toner {
        return false;
    }

    if let (Some(cand_pct), Some(cur_pct)) = (candidate.percent, current.percent) {
        return cand_pct > cur_pct;
    }

    if candidate.percent.is_some() && current.percent.is_none() {
        return true;
    }

    false
}

pub async fn poll_supplies(
    session: &SnmpSession<'_>,
    req_id: &mut i32,
    brother_toner_pcts: &BTreeMap<String, u8>,
    details: &mut PrinterPollDetails,
) {
    #[derive(Default)]
    struct RawSupply {
        colorant_idx: Option<i64>,
        supply_type: Option<i64>,
        description: Option<String>,
        max_capacity: Option<i32>,
        level: Option<i32>,
    }

    let mut supplies_map: BTreeMap<Vec<u32>, RawSupply> = BTreeMap::new();
    snmp_walk_columns(
        session,
        req_id,
        OID_PRT_MARKER_SUPPLIES_ENTRY,
        SUPPLY_WALK_COLUMNS,
        MAX_SUPPLY_WALK_STEPS,
        |instance_key, col, val| {
            let entry = supplies_map.entry(instance_key).or_default();
            match col {
                SUPPLY_COL_COLORANT_INDEX => entry.colorant_idx = val.as_i64(),
                SUPPLY_COL_TYPE => entry.supply_type = val.as_i64(),
                SUPPLY_COL_DESCRIPTION => entry.description = val.as_str(),
                SUPPLY_COL_MAX_CAPACITY => entry.max_capacity = val.as_i64().map(|v| v as i32),
                SUPPLY_COL_LEVEL => entry.level = val.as_i64().map(|v| v as i32),
                _ => {}
            }
        },
    )
    .await;

    let colorants = poll_colorants(session, req_id).await;

    for (_instance, raw) in supplies_map {
        let mut level = raw.level.unwrap_or(SUPPLY_LEVEL_UNKNOWN);
        let mut max_capacity = raw.max_capacity.unwrap_or(DEFAULT_MAX_CAPACITY);
        let colorant_str = raw
            .colorant_idx
            .and_then(|idx| u32::try_from(idx).ok())
            .and_then(|idx| colorants.get(&idx).map(|s| s.as_str()));

        let desc = raw
            .description
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                colorant_str
                    .map(|c| {
                        let mut ch = c.chars();
                        match ch.next() {
                            Some(f) => {
                                format!("{} Toner", f.to_uppercase().collect::<String>() + ch.as_str())
                            }
                            None => "Toner".to_string(),
                        }
                    })
                    .unwrap_or_else(|| "Toner Supply".to_string())
            });

        let supply_type = supply_type_label(raw.supply_type, &desc);
        if !is_primary_toner_or_ink(&supply_type, &desc) {
            continue;
        }

        let color = infer_supply_color(&desc, colorant_str);
        let mut percent = compute_percent(level, max_capacity);

        if percent.is_none()
            && let Some(&br_pct) = brother_toner_pcts.get(&color)
        {
            percent = Some(br_pct);
            level = i32::from(br_pct);
            max_capacity = DEFAULT_MAX_CAPACITY;
        }

        let supply = TonerSupply {
            name: desc,
            color,
            level,
            max_capacity,
            percent,
            supply_type,
        };

        if let Some(existing) = details
            .toners
            .iter_mut()
            .find(|t| t.color == supply.color && t.name == supply.name)
        {
            if should_replace_supply(&supply, existing) {
                *existing = supply;
            }
        } else {
            details.toners.push(supply);
        }
    }


    if details.toners.is_empty() && !brother_toner_pcts.is_empty() {
        for (color, label) in [
            ("black", "Black Toner Cartridge"),
            ("cyan", "Cyan Toner Cartridge"),
            ("magenta", "Magenta Toner Cartridge"),
            ("yellow", "Yellow Toner Cartridge"),
        ] {
            if let Some(&pct) = brother_toner_pcts.get(color) {
                details.toners.push(TonerSupply {
                    name: label.to_string(),
                    color: color.to_string(),
                    level: i32::from(pct),
                    max_capacity: DEFAULT_MAX_CAPACITY,
                    percent: Some(pct),
                    supply_type: "toner".to_string(),
                });
            }
        }
    }

    if details.is_color.is_none() {
        let has_cmy_toner = details.toners.iter().any(|t| {
            matches!(t.color.as_str(), "cyan" | "magenta" | "yellow")
        });
        if has_cmy_toner {
            details.is_color = Some(true);
        } else if !colorants.is_empty() {
            let has_cmy_colorant = colorants.values().any(|val| {
                let v = val.to_lowercase();
                v.contains("cyan") || v.contains("magenta") || v.contains("yellow")
            });
            if has_cmy_colorant {
                details.is_color = Some(true);
            } else if colorants.values().any(|v| v.to_lowercase().contains("black")) {
                details.is_color = Some(false);
            }
        } else if !details.toners.is_empty() {
            let only_black = details.toners.iter().all(|t| {
                matches!(t.color.as_str(), "black" | "waste" | "drum" | "maintenance")
            });
            if only_black {
                details.is_color = Some(false);
            }
        }
    }
}

pub async fn poll_alerts(
    session: &SnmpSession<'_>,
    req_id: &mut i32,
    details: &mut PrinterPollDetails,
    paper_signals: &mut PaperOutSignals,
) {
    #[derive(Default)]
    struct RawAlert {
        severity: Option<i64>,
        group: Option<i64>,
        group_index: Option<i64>,
        code: Option<i64>,
        description: Option<String>,
    }

    let mut alerts_map: BTreeMap<Vec<u32>, RawAlert> = BTreeMap::new();
    snmp_walk_columns(
        session,
        req_id,
        OID_PRT_ALERT_ENTRY,
        ALERT_WALK_COLUMNS,
        MAX_ALERT_WALK_STEPS,
        |instance_key, col, val| {
            let entry = alerts_map.entry(instance_key).or_default();
            match col {
                ALERT_COL_SEVERITY => entry.severity = val.as_i64(),
                ALERT_COL_GROUP => entry.group = val.as_i64(),
                ALERT_COL_GROUP_INDEX => entry.group_index = val.as_i64(),
                ALERT_COL_CODE => entry.code = val.as_i64(),
                ALERT_COL_DESCRIPTION => entry.description = val.as_str().filter(|s| !s.is_empty()),
                _ => {}
            }
        },
    )
    .await;

    for (_instance, alert) in alerts_map {
        let is_jam_code = alert.code == Some(ALERT_CODE_JAM);
        let is_jam_text = alert.description.as_deref().is_some_and(is_paper_jam_text);
        if is_jam_code || is_jam_text {
            details.paper_jam = true;
        }

        let is_media_empty_code = alert.code == Some(ALERT_CODE_INPUT_MEDIA_EMPTY);
        let is_manual_request_code = alert.code == Some(ALERT_CODE_INPUT_MANUAL_REQUEST);
        let is_input_subunit_empty =
            alert.group == Some(ALERT_GROUP_INPUT) && alert.code == Some(ALERT_CODE_SUBUNIT_EMPTY);
        let is_empty_text = alert.description.as_deref().is_some_and(is_out_of_paper_text);
        let tray_idx = (alert.group == Some(ALERT_GROUP_INPUT))
            .then_some(alert.group_index)
            .flatten()
            .filter(|&i| i > 0);

        if is_media_empty_code || is_input_subunit_empty || is_empty_text {
            paper_signals.has_corroborating_signal = true;
            if let Some(idx) = tray_idx {
                paper_signals.empty_alert_tray_indices.insert(idx);
            }
            let warning_subunit_only = !is_media_empty_code
                && !is_empty_text
                && is_input_subunit_empty
                && alert.severity == Some(ALERT_SEVERITY_WARNING);
            if !warning_subunit_only {
                if tray_idx.is_some() {
                    paper_signals.alert_out_of_paper = true;
                } else {
                    paper_signals.device_out_of_paper = true;
                }
            }
        }

        if is_manual_request_code {
            paper_signals.has_corroborating_signal = true;
            paper_signals.device_out_of_paper = true;
        }

        if (is_jam_text || is_empty_text)
            && details.status_message.is_none()
            && let Some(desc) = alert.description
        {
            details.status_message = Some(desc);
        }
    }
}

pub async fn poll_input_trays(
    session: &SnmpSession<'_>,
    req_id: &mut i32,
) -> Vec<RawInputTray> {
    let mut trays_map: BTreeMap<Vec<u32>, RawInputTray> = BTreeMap::new();
    snmp_walk_columns(
        session,
        req_id,
        OID_PRT_INPUT_ENTRY,
        INPUT_WALK_COLUMNS,
        MAX_INPUT_WALK_STEPS,
        |instance_key, col, val| {
            let entry = trays_map
                .entry(instance_key.clone())
                .or_insert_with(|| RawInputTray {
                    index: instance_key.last().copied().map(i64::from),
                    ..Default::default()
                });
            match col {
                INPUT_COL_TYPE => entry.input_type = val.as_i64(),
                INPUT_COL_MAX_CAPACITY => entry.max_capacity = val.as_i64(),
                INPUT_COL_CURRENT_LEVEL => entry.current_level = val.as_i64(),
                INPUT_COL_STATUS => entry.status = val.as_i64(),
                INPUT_COL_NAME => entry.name = val.as_str().filter(|s| !s.is_empty()),
                INPUT_COL_DESCRIPTION => entry.description = val.as_str().filter(|s| !s.is_empty()),
                _ => {}
            }
        },
    )
    .await;

    trays_map.into_values().collect()
}

pub async fn poll_media_paths(
    session: &SnmpSession<'_>,
    req_id: &mut i32,
    details: &mut PrinterPollDetails,
) {
    #[derive(Default)]
    struct RawMediaPath {
        path_type: Option<i64>,
        description: Option<String>,
    }

    let mut paths_map: BTreeMap<Vec<u32>, RawMediaPath> = BTreeMap::new();
    snmp_walk_columns(
        session,
        req_id,
        OID_PRT_MEDIA_PATH_ENTRY,
        MEDIA_PATH_WALK_COLUMNS,
        MAX_MEDIA_PATH_WALK_STEPS,
        |instance_key, col, val| {
            let entry = paths_map.entry(instance_key).or_default();
            match col {
                MEDIA_PATH_COL_TYPE => entry.path_type = val.as_i64(),
                MEDIA_PATH_COL_DESCRIPTION => entry.description = val.as_str(),
                _ => {}
            }
        },
    )
    .await;

    let mut has_duplex = false;
    let mut has_simplex = false;

    for (_instance, raw) in paths_map {
        let is_duplex_type = matches!(raw.path_type, Some(3 | 4));
        let is_duplex_desc = raw
            .description
            .as_deref()
            .map(|d| d.to_lowercase().contains("duplex"))
            .unwrap_or(false);

        if is_duplex_type || is_duplex_desc {
            has_duplex = true;
        }

        let is_simplex_type = raw.path_type == Some(5);
        let is_simplex_desc = raw
            .description
            .as_deref()
            .map(|d| d.to_lowercase().contains("simplex"))
            .unwrap_or(false);

        if is_simplex_type || is_simplex_desc {
            has_simplex = true;
        }
    }

    if has_duplex {
        details.is_duplex = Some(true);
    } else if has_simplex {
        details.is_duplex = Some(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_console_lines() {
        assert_eq!(format_console_lines(&[]), None);
        assert_eq!(
            format_console_lines(&["Ready".to_string()]),
            Some("Ready".to_string())
        );
        assert_eq!(
            format_console_lines(&["Ready".to_string(), "Secure".to_string()]),
            Some("Ready; Secure".to_string())
        );
    }

    #[test]
    fn test_should_replace_supply_prefers_active_cartridge() {
        let empty_slot = TonerSupply {
            name: "Black Toner Cartridge".to_string(),
            color: "black".to_string(),
            level: 0,
            max_capacity: -2,
            percent: Some(0),
            supply_type: "toner".to_string(),
        };

        let available_slot = TonerSupply {
            name: "Black Toner Cartridge".to_string(),
            color: "black".to_string(),
            level: SUPPLY_LEVEL_SOME_REMAINING,
            max_capacity: -2,
            percent: None,
            supply_type: "toner".to_string(),
        };

        assert!(should_replace_supply(&available_slot, &empty_slot));
        assert!(!should_replace_supply(&empty_slot, &available_slot));

        let higher_pct = TonerSupply {
            name: "Black Toner Cartridge".to_string(),
            color: "black".to_string(),
            level: 80,
            max_capacity: 100,
            percent: Some(80),
            supply_type: "toner".to_string(),
        };

        let lower_pct = TonerSupply {
            name: "Black Toner Cartridge".to_string(),
            color: "black".to_string(),
            level: 20,
            max_capacity: 100,
            percent: Some(20),
            supply_type: "toner".to_string(),
        };

        assert!(should_replace_supply(&higher_pct, &lower_pct));
        assert!(!should_replace_supply(&lower_pct, &higher_pct));
    }

    #[tokio::test]
    async fn test_poll_alerts_and_input_trays_multi_tray_snmp() {
        use super::super::ber::{
            PDU_GET_RESPONSE, SNMP_VERSION_2C, SnmpVal, decode_oid, decode_signed_int,
            encode_integer, encode_oid, encode_tlv, parse_ber_tlv,
        };
        use std::ops::Bound;
        use tokio::net::UdpSocket;

        const ASN1_OCTET_STRING: u8 = 0x04;
        const ASN1_NULL: u8 = 0x05;
        const ASN1_SEQUENCE: u8 = 0x30;

        let mut mib: BTreeMap<Vec<u32>, SnmpVal> = BTreeMap::new();

        // prtInputTable entries: Tray 1 has 250 sheets, Tray 2 is empty.
        let mut insert_input = |idx: u32, kind: i64, max: i64, level: i64, st: i64, name: &str| {
            let mut add = |col: u32, val: SnmpVal| {
                let mut oid = OID_PRT_INPUT_ENTRY.to_vec();
                oid.extend([col, 1, idx]);
                mib.insert(oid, val);
            };
            add(INPUT_COL_TYPE, SnmpVal::Int(kind));
            add(INPUT_COL_MAX_CAPACITY, SnmpVal::Int(max));
            add(INPUT_COL_CURRENT_LEVEL, SnmpVal::Int(level));
            add(INPUT_COL_STATUS, SnmpVal::Int(st));
            add(INPUT_COL_NAME, SnmpVal::Bytes(name.as_bytes().to_vec()));
            add(INPUT_COL_DESCRIPTION, SnmpVal::Bytes(name.as_bytes().to_vec()));
        };
        insert_input(1, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 250, 0, "Tray 1");
        insert_input(2, INPUT_TYPE_SHEET_FEED_AUTO_REMOVABLE, 500, 0, 16, "Tray 2");

        // prtAlertTable entry 1: Tray 2 empty (group = 8, group_index = 2, code = 808).
        let mut add_alert = |col: u32, val: SnmpVal| {
            let mut oid = OID_PRT_ALERT_ENTRY.to_vec();
            oid.extend([col, 1, 1]);
            mib.insert(oid, val);
        };
        add_alert(ALERT_COL_SEVERITY, SnmpVal::Int(3));
        add_alert(ALERT_COL_GROUP, SnmpVal::Int(ALERT_GROUP_INPUT));
        add_alert(ALERT_COL_GROUP_INDEX, SnmpVal::Int(2));
        add_alert(ALERT_COL_CODE, SnmpVal::Int(ALERT_CODE_INPUT_MEDIA_EMPTY));
        add_alert(ALERT_COL_DESCRIPTION, SnmpVal::Bytes(b"Tray 2 Empty".to_vec()));

        let agent = UdpSocket::bind("127.0.0.1:0").await.expect("bind mock agent");
        let agent_addr = agent.local_addr().expect("agent local addr");

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok((n, peer)) = agent.recv_from(&mut buf).await {
                let pkt = &buf[..n];
                let mut pos = 0;
                let (_, seq_start, _) = parse_ber_tlv(pkt, &mut pos).unwrap();
                let mut inner = seq_start;
                let _ = parse_ber_tlv(pkt, &mut inner).unwrap();
                let _ = parse_ber_tlv(pkt, &mut inner).unwrap();
                let (_, pdu_start, _) = parse_ber_tlv(pkt, &mut inner).unwrap();
                let mut pdu_pos = pdu_start;
                let (_, id_start, id_len) = parse_ber_tlv(pkt, &mut pdu_pos).unwrap();
                let req_id = decode_signed_int(&pkt[id_start..id_start + id_len]) as i32;
                let _ = parse_ber_tlv(pkt, &mut pdu_pos).unwrap();
                let _ = parse_ber_tlv(pkt, &mut pdu_pos).unwrap();
                let (_, vbl_start, vbl_len) = parse_ber_tlv(pkt, &mut pdu_pos).unwrap();

                let mut vbl_pos = vbl_start;
                let vbl_end = vbl_start + vbl_len;
                let mut resp_vbs = Vec::new();
                while vbl_pos < vbl_end {
                    let (_, vb_start, _) = parse_ber_tlv(pkt, &mut vbl_pos).unwrap();
                    let mut vb_pos = vb_start;
                    let (_, oid_start, oid_len) = parse_ber_tlv(pkt, &mut vb_pos).unwrap();
                    let req_oid = decode_oid(&pkt[oid_start..oid_start + oid_len]);

                    if let Some((next_oid, val)) = mib
                        .range((Bound::Excluded(req_oid.clone()), Bound::Unbounded))
                        .next()
                    {
                        let mut vb = encode_oid(next_oid);
                        match val {
                            SnmpVal::Int(i) => vb.extend(encode_integer(*i as i32)),
                            SnmpVal::Bytes(b) => vb.extend(encode_tlv(ASN1_OCTET_STRING, b)),
                        }
                        resp_vbs.extend(encode_tlv(ASN1_SEQUENCE, &vb));
                    } else {
                        let mut vb = encode_oid(&req_oid);
                        vb.extend_from_slice(&[ASN1_NULL, 0x00]);
                        resp_vbs.extend(encode_tlv(ASN1_SEQUENCE, &vb));
                    }
                }

                let mut pdu_inner = Vec::new();
                pdu_inner.extend(encode_integer(req_id));
                pdu_inner.extend(encode_integer(0));
                pdu_inner.extend(encode_integer(0));
                pdu_inner.extend(encode_tlv(ASN1_SEQUENCE, &resp_vbs));

                let mut msg_inner = Vec::new();
                msg_inner.extend(encode_integer(SNMP_VERSION_2C));
                msg_inner.extend(encode_tlv(ASN1_OCTET_STRING, b"public"));
                msg_inner.extend(encode_tlv(PDU_GET_RESPONSE, &pdu_inner));

                let resp = encode_tlv(ASN1_SEQUENCE, &msg_inner);
                let _ = agent.send_to(&resp, peer).await;
            }
        });

        let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        client.connect(agent_addr).await.expect("connect client");
        let session = SnmpSession {
            sock: &client,
            version: SNMP_VERSION_2C,
            community: "public",
        };
        let mut req_id = 100;
        let mut details = PrinterPollDetails::default();
        let mut paper_signals = PaperOutSignals::default();

        poll_alerts(&session, &mut req_id, &mut details, &mut paper_signals).await;
        let trays = poll_input_trays(&session, &mut req_id).await;
        server_task.abort();

        assert!(paper_signals.alert_out_of_paper);
        assert!(paper_signals.empty_alert_tray_indices.contains(&2));
        assert_eq!(details.status_message.as_deref(), Some("Tray 2 Empty"));
        assert_eq!(trays.len(), 2);
        assert_eq!(trays[0].index, Some(1));
        assert_eq!(trays[0].current_level, Some(250));
        assert_eq!(trays[1].index, Some(2));
        assert_eq!(trays[1].current_level, Some(0));

        assert_eq!(
            resolve_out_of_paper(&trays, &paper_signals),
            PaperOutResolution {
                out_of_paper: false,
                tray_paper_evidence: Some(false),
            }
        );
    }
}

