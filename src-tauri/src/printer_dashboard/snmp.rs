pub mod ber;
pub mod ipp;
pub mod oids;
pub mod parsers;
pub mod walk;

pub use parsers::{
    PaperOutSignals, clean_vendor_name, extract_printer_make, infer_capabilities_from_model,
    infer_supply_color, is_out_of_paper_text, is_paper_jam_text, is_primary_toner_or_ink,
    parse_brother_maintenance_bytes, parse_hr_error_state, resolve_out_of_paper,
};

use super::types::{TonerSupply, normalize_snmp_community};
use ber::{SNMP_VERSION_1, SNMP_VERSION_2C, SnmpSession};
use ipp::poll_ipp;
use std::net::ToSocketAddrs;
use tokio::net::UdpSocket;
use walk::{poll_alerts, poll_general_info, poll_input_trays, poll_media_paths, poll_supplies};

const SNMP_PORT: u16 = 161;
const INITIAL_SNMP_REQUEST_ID: i32 = 100;

#[derive(Debug, Default, Clone)]
pub struct PrinterPollDetails {
    pub toners: Vec<TonerSupply>,
    pub detected_make: Option<String>,
    pub detected_model: Option<String>,
    pub detected_location: Option<String>,
    pub serial_number: Option<String>,
    pub page_count: Option<u64>,
    pub printer_state: Option<String>,
    pub status_message: Option<String>,
    pub paper_jam: bool,
    pub out_of_paper: bool,
    pub tray_paper_evidence: Option<bool>,
    pub is_color: Option<bool>,
    pub is_duplex: Option<bool>,
}

impl PrinterPollDetails {
    fn merge_ipp_fallback(&mut self, ipp_data: PrinterPollDetails) {
        if self.toners.is_empty() {
            self.toners = ipp_data.toners;
        }
        if self.detected_make.is_none() {
            self.detected_make = ipp_data.detected_make;
        }
        if self.detected_model.is_none() {
            self.detected_model = ipp_data.detected_model;
        }
        if self.detected_location.is_none() {
            self.detected_location = ipp_data.detected_location;
        }
        if self.printer_state.is_none() {
            self.printer_state = ipp_data.printer_state;
        }
        if self.status_message.is_none() {
            self.status_message = ipp_data.status_message;
        }
        if self.is_color.is_none() {
            self.is_color = ipp_data.is_color;
        }
        if self.is_duplex.is_none() {
            self.is_duplex = ipp_data.is_duplex;
        }
        self.paper_jam |= ipp_data.paper_jam;
        match (self.tray_paper_evidence, ipp_data.tray_paper_evidence) {
            // Keep SNMP's per-tray conclusion whenever prtInputTable already proved paper status.
            (Some(_), _) => {}
            (None, Some(all_empty)) => {
                self.out_of_paper = all_empty;
                self.tray_paper_evidence = Some(all_empty);
            }
            (None, None) => {
                self.out_of_paper |= ipp_data.out_of_paper;
            }
        }
    }
}

fn apply_capability_fallbacks(details: &mut PrinterPollDetails) {
    if details.is_color.is_none() {
        let has_cmy_toner = details
            .toners
            .iter()
            .any(|t| matches!(t.color.as_str(), "cyan" | "magenta" | "yellow"));
        if has_cmy_toner {
            details.is_color = Some(true);
        } else if !details.toners.is_empty() {
            let only_black = details
                .toners
                .iter()
                .all(|t| matches!(t.color.as_str(), "black" | "waste" | "drum" | "maintenance"));
            if only_black {
                details.is_color = Some(false);
            }
        }
    }

    let (inferred_color, inferred_duplex) = infer_capabilities_from_model(
        details.detected_model.as_deref(),
        details.status_message.as_deref(),
    );

    if details.is_color.is_none() {
        details.is_color = inferred_color;
    }
    if details.is_duplex.is_none() {
        details.is_duplex = inferred_duplex;
    }
}

async fn poll_snmp_with_version(
    sock: &UdpSocket,
    version: i32,
    community: &str,
    req_id: &mut i32,
) -> Option<PrinterPollDetails> {
    let session = SnmpSession {
        sock,
        version,
        community,
    };
    let mut details = PrinterPollDetails::default();
    let mut paper_signals = PaperOutSignals::default();

    let brother_toner_pcts =
        poll_general_info(&session, req_id, &mut details, &mut paper_signals).await?;
    poll_supplies(
        &session,
        req_id,
        &brother_toner_pcts,
        &mut details,
    )
    .await;
    poll_media_paths(&session, req_id, &mut details).await;
    poll_alerts(&session, req_id, &mut details, &mut paper_signals).await;
    let input_trays = poll_input_trays(&session, req_id).await;
    let paper_resolution = resolve_out_of_paper(&input_trays, &paper_signals);
    details.out_of_paper = paper_resolution.out_of_paper;
    details.tray_paper_evidence = paper_resolution.tray_paper_evidence;

    Some(details)
}

async fn poll_snmp(host: &str, community: &str) -> Option<PrinterPollDetails> {
    let host_owned = host.to_string();
    let target_addr = tokio::task::spawn_blocking(move || {
        if let Ok(ip) = host_owned.parse::<std::net::IpAddr>() {
            Some(std::net::SocketAddr::new(ip, SNMP_PORT))
        } else {
            format!("{host_owned}:{SNMP_PORT}")
                .to_socket_addrs()
                .ok()?
                .next()
        }
    })
    .await
    .ok()??;

    let bind_addr = if target_addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind_addr).await.ok()?;
    sock.connect(target_addr).await.ok()?;

    let mut req_id = INITIAL_SNMP_REQUEST_ID;

    // Prefer SNMPv2c for performance, falling back to SNMPv1 for legacy agents.
    if let Some(details) =
        poll_snmp_with_version(&sock, SNMP_VERSION_2C, community, &mut req_id).await
    {
        return Some(details);
    }

    poll_snmp_with_version(&sock, SNMP_VERSION_1, community, &mut req_id).await
}

pub async fn poll_printer_details(host: &str, community: &str) -> PrinterPollDetails {
    let comm = normalize_snmp_community(community);

    let mut details = if let Some(mut snmp_data) = poll_snmp(host, comm).await {
        if (snmp_data.toners.is_empty()
            || snmp_data.is_color.is_none()
            || snmp_data.is_duplex.is_none()
            || (snmp_data.out_of_paper && snmp_data.tray_paper_evidence.is_none()))
            && let Some(ipp_data) = poll_ipp(host).await
        {
            snmp_data.merge_ipp_fallback(ipp_data);
        }
        snmp_data
    } else {
        poll_ipp(host).await.unwrap_or_default()
    };

    apply_capability_fallbacks(&mut details);

    details
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_ipp_fallback_respects_tray_paper_evidence() {
        // SNMP tray evidence Some(false) must not be overridden by IPP out_of_paper.
        let mut snmp = PrinterPollDetails {
            out_of_paper: false,
            tray_paper_evidence: Some(false),
            ..Default::default()
        };
        snmp.merge_ipp_fallback(PrinterPollDetails {
            out_of_paper: true,
            tray_paper_evidence: Some(true),
            ..Default::default()
        });
        assert!(!snmp.out_of_paper);
        assert_eq!(snmp.tray_paper_evidence, Some(false));

        // SNMP tray evidence Some(true) must stay true even if IPP says false.
        let mut snmp_all_empty = PrinterPollDetails {
            out_of_paper: true,
            tray_paper_evidence: Some(true),
            ..Default::default()
        };
        snmp_all_empty.merge_ipp_fallback(PrinterPollDetails {
            out_of_paper: false,
            tray_paper_evidence: Some(false),
            ..Default::default()
        });
        assert!(snmp_all_empty.out_of_paper);
        assert_eq!(snmp_all_empty.tray_paper_evidence, Some(true));

        // SNMP has no tray evidence (None), while IPP proves a tray has paper Some(false).
        let mut snmp_none_clear = PrinterPollDetails {
            out_of_paper: true,
            tray_paper_evidence: None,
            ..Default::default()
        };
        snmp_none_clear.merge_ipp_fallback(PrinterPollDetails {
            out_of_paper: false,
            tray_paper_evidence: Some(false),
            ..Default::default()
        });
        assert!(!snmp_none_clear.out_of_paper);
        assert_eq!(snmp_none_clear.tray_paper_evidence, Some(false));

        // SNMP has no tray evidence (None), while IPP proves all trays empty Some(true).
        let mut snmp_none_empty = PrinterPollDetails {
            out_of_paper: false,
            tray_paper_evidence: None,
            ..Default::default()
        };
        snmp_none_empty.merge_ipp_fallback(PrinterPollDetails {
            out_of_paper: true,
            tray_paper_evidence: Some(true),
            ..Default::default()
        });
        assert!(snmp_none_empty.out_of_paper);
        assert_eq!(snmp_none_empty.tray_paper_evidence, Some(true));

        // Neither SNMP nor IPP has tray evidence: fallback ORs out_of_paper.
        let mut neither = PrinterPollDetails {
            out_of_paper: false,
            tray_paper_evidence: None,
            ..Default::default()
        };
        neither.merge_ipp_fallback(PrinterPollDetails {
            out_of_paper: true,
            tray_paper_evidence: None,
            ..Default::default()
        });
        assert!(neither.out_of_paper);
        assert_eq!(neither.tray_paper_evidence, None);
    }
}
