//! What the estate is made of.
//!
//! Implements `spec/15-dashboard.md` §3.1: "Flow definitions mirror
//! `01-architecture.md` §2.1 — the same flows, the same queue names,
//! resolved from the same environment variables."
//!
//! # Identity is the `WORKFLOW_ID`, and nothing else
//!
//! Every alarm rule, every Log Analytics query and every telemetry event
//! keys on `workflow_id` (`spec/04-observability.md` §1). A flow the
//! dashboard calls by a different name is a flow whose alarms match
//! nothing — and match nothing *quietly*, reporting `unknown` forever
//! rather than failing.
//!
//! The Python has exactly that defect for the outbound flow; see
//! `spec/15-dashboard.md` §9.5.

/// One end-to-end message path (`spec/01-architecture.md` §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    /// The `WORKFLOW_ID` every service in this flow emits.
    ///
    /// The join key for telemetry and alarms. Not a display name.
    pub workflow_id: &'static str,
    /// What an operator sees.
    pub label: &'static str,
    /// The source system.
    pub source: &'static str,
    /// The destination.
    pub destination: &'static str,
    /// The ingress port (`spec/01-architecture.md` §2.1.2).
    pub port: u16,
    /// The transformer, when the flow has one.
    pub transformer: Option<&'static str>,
}

/// Every flow of `spec/01-architecture.md` §2.1.
///
/// A `const` rather than discovery: §3.1 says these mirror the architecture
/// specification, and a dashboard that discovered a flow the estate does
/// not have would be showing something nobody can act on.
///
/// # Examples
///
/// ```
/// use dashboard::flows::{FLOWS, flow};
///
/// let phw = flow("phw-to-mpi").expect("the PHW flow");
/// assert_eq!(phw.port, 2575);
/// assert_eq!(phw.transformer, Some("hl7-phw-transformer"));
///
/// // The outbound flow is `mpi-to-topic`, which is what the services
/// // actually emit -- see spec/15-dashboard.md §9.5.
/// assert!(flow("mpi-to-topic").is_some());
/// assert!(flow("mpi-outbound").is_none(), "the Python's name is not a workflow id");
/// ```
pub const FLOWS: [Flow; 18] = [
    Flow {
        workflow_id: "phw-to-mpi",
        label: "PHW → MPI",
        source: "PHW",
        destination: "MPI",
        port: 2575,
        transformer: Some("hl7-phw-transformer"),
    },
    Flow {
        workflow_id: "paris-to-mpi",
        label: "Paris → MPI",
        source: "Paris",
        destination: "MPI",
        port: 2577,
        transformer: None,
    },
    Flow {
        workflow_id: "chemocare-to-mpi",
        label: "ChemoCare → MPI",
        source: "ChemoCare",
        destination: "MPI",
        port: 2578,
        transformer: Some("hl7-chemo-transformer"),
    },
    Flow {
        workflow_id: "pims-to-mpi",
        label: "PIMS → MPI",
        source: "PIMS",
        destination: "MPI",
        port: 2579,
        transformer: Some("hl7-pims-transformer"),
    },
    Flow {
        workflow_id: "mpi-to-topic",
        label: "MPI → Topic",
        source: "MPI",
        destination: "Downstream systems",
        port: 2580,
        transformer: None,
    },
    Flow {
        workflow_id: "wds-to-mpi",
        label: "WDS → MPI",
        source: "WDS",
        destination: "MPI",
        port: 2582,
        transformer: None,
    },
    Flow {
        workflow_id: "wds-to-cdr",
        label: "WDS → CDR",
        source: "WDS",
        destination: "Care Data Repository",
        port: 2582,
        transformer: Some("hl7-core-reference-transformer"),
    },
    Flow {
        workflow_id: "mosaiq-to-mpi",
        label: "Mosaiq → MPI",
        source: "Mosaiq",
        destination: "MPI",
        port: 2583,
        transformer: None,
    },
    Flow {
        workflow_id: "risp-to-mpi",
        label: "RISP → MPI",
        source: "RISP",
        destination: "MPI",
        port: 8080,
        transformer: Some("hl7-core-reference-transformer"),
    },
    Flow {
        workflow_id: "risp-to-wrrs",
        label: "RISP → WRRS",
        source: "RISP",
        destination: "WRRS",
        port: 8080,
        transformer: None,
    },
    Flow {
        workflow_id: "lims-to-hub",
        label: "LIMS → MPI",
        source: "LIMS",
        destination: "MPI",
        port: 8080,
        transformer: None,
    },
    Flow {
        workflow_id: "lims-to-trrr",
        label: "LIMS → TRRR",
        source: "LIMS",
        destination: "TRRR",
        port: 8080,
        transformer: Some("lims-trrr-mapper"),
    },
    Flow {
        workflow_id: "lims-to-wrrs",
        label: "LIMS → WRRS",
        source: "LIMS",
        destination: "WRRS",
        port: 8080,
        transformer: None,
    },
    Flow {
        workflow_id: "pms-to-mpi",
        label: "CAV PMS → MPI",
        source: "CAV PMS",
        destination: "MPI",
        port: 2585,
        transformer: None,
    },
    Flow {
        workflow_id: "cav-pms-to-wcrs",
        label: "CAV PMS → WCRS",
        source: "CAV PMS",
        destination: "WCRS",
        port: 2585,
        transformer: None,
    },
    Flow {
        workflow_id: "cav-pms-to-wrrs",
        label: "CAV PMS → WRRS",
        source: "CAV PMS",
        destination: "WRRS",
        port: 2585,
        transformer: None,
    },
    Flow {
        workflow_id: "cav-pms-to-trrr",
        label: "CAV PMS → TRRR",
        source: "CAV PMS",
        destination: "TRRR",
        port: 2585,
        transformer: Some("lims-trrr-mapper"),
    },
    Flow {
        workflow_id: "wpas-to-proms",
        label: "WPAS → PROMs",
        source: "WPAS",
        destination: "Promptly",
        port: 8080,
        transformer: Some("xml-fhir-proms-transformer"),
    },
];

/// The flow with this `WORKFLOW_ID`.
#[must_use]
pub fn flow(workflow_id: &str) -> Option<&'static Flow> {
    FLOWS.iter().find(|f| f.workflow_id == workflow_id)
}

/// Every `WORKFLOW_ID`, for a query's `in (...)` list.
#[must_use]
pub fn workflow_ids() -> Vec<String> {
    FLOWS.iter().map(|f| f.workflow_id.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_flow_of_the_architecture_table_is_here() {
        // spec/01-architecture.md §2.1, every row.
        let ids: Vec<&str> = FLOWS.iter().map(|f| f.workflow_id).collect();

        assert_eq!(
            ids,
            vec![
                "phw-to-mpi",
                "paris-to-mpi",
                "chemocare-to-mpi",
                "pims-to-mpi",
                "mpi-to-topic",
                "wds-to-mpi",
                "wds-to-cdr",
                "mosaiq-to-mpi",
                "risp-to-mpi",
                "risp-to-wrrs",
                "lims-to-hub",
                "lims-to-trrr",
                "lims-to-wrrs",
                "pms-to-mpi",
                "cav-pms-to-wcrs",
                "cav-pms-to-wrrs",
                "cav-pms-to-trrr",
                "wpas-to-proms",
            ]
        );
    }

    #[test]
    fn the_outbound_flow_is_named_what_the_services_emit() {
        // spec/15-dashboard.md §9.5 — THE test of this file.
        //
        // `local/mpi-hl7-server.env` sets `WORKFLOW_ID="mpi-to-topic"`. The
        // Python's dashboard calls the same flow `mpi-outbound`, so an
        // alarm rule created against it matches no telemetry at all — and
        // reports `unknown` rather than failing, which looks like a quiet
        // flow rather than a wrong name.
        assert!(flow("mpi-to-topic").is_some());
        assert!(flow("mpi-outbound").is_none());
    }

    #[test]
    fn the_flows_are_the_ones_the_services_report() {
        // spec/15-dashboard.md §3.1.2 — THE test of this file. The LIMS flow
        // was `lims-soapserver` here while the Hub's service sends
        // `lims-to-hub`, and nine flows were missing: an alarm on one of them
        // reports `unknown` for ever, and nothing says that the name is wrong.
        //
        // Neither of these two is a flow: one is a sample of a sender with no
        // source, the other a placeholder.
        const NOT_FLOWS: [&str; 2] = ["soap-sender", "local-workflow"];
        let local = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/");

        let mut reported = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(local).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "env") {
                continue;
            }
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                if let Some((key, value)) = line.split_once('=')
                    && ["WORKFLOW_ID", "WRRS_WORKFLOW_ID"].contains(&key.trim())
                {
                    reported.insert(value.trim().trim_matches('"').to_string());
                }
            }
        }
        for name in NOT_FLOWS {
            assert!(reported.remove(name), "{name} is no longer an exception");
        }

        let shown: std::collections::BTreeSet<String> = workflow_ids().into_iter().collect();
        assert_eq!(shown, reported);
    }

    #[test]
    fn no_two_flows_share_an_id() {
        let ids: std::collections::BTreeSet<&str> = FLOWS.iter().map(|f| f.workflow_id).collect();
        assert_eq!(ids.len(), FLOWS.len(), "duplicate workflow id");
    }

    #[test]
    fn flows_on_one_mllp_port_have_one_source() {
        // §2.1.2. One server feeds several flows (WDS → MPI and WDS → CDR), so
        // a shared port is right; two sources on one port is a mistake. An
        // HTTP server always listens on 8080, in a container app of its own.
        for a in FLOWS.iter().filter(|f| f.port != 8080) {
            for b in FLOWS.iter().filter(|f| f.port == a.port) {
                assert_eq!(a.source, b.source, "port {}", a.port);
            }
        }
    }

    #[test]
    fn every_workflow_id_survives_the_kql_sanitiser_unchanged() {
        // §4.4 strips anything outside `[A-Za-z0-9_-]`. A flow whose id did
        // not survive would be queried under a *different* name than it
        // reports itself as, and would silently never match.
        for flow in &FLOWS {
            assert_eq!(
                crate::kql::identifier(flow.workflow_id),
                flow.workflow_id,
                "{} is changed by the sanitiser",
                flow.workflow_id
            );
        }
    }

    #[test]
    fn the_id_list_is_what_a_query_needs() {
        let ids = workflow_ids();

        assert_eq!(ids.len(), FLOWS.len());
        assert!(ids.contains(&"phw-to-mpi".to_string()));
    }
}
