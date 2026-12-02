//! ERC (electrical rule check) — mcc `erc` RPC consumed as diagnostics.
//!
//! The checks are workspace-level (they run the flat net build of the top
//! module), so they cannot ride the per-document `diagnostics` RPC. Instead
//! [`run_and_cache`] is triggered by an explicit save or `mcode.buildProject`,
//! stores the violations grouped by file in [`crate::state::ErcState`], and
//! every publish merges the cache under the source tag `mcc-erc`.

use crate::mccsrv::MccServer;
use crate::state::WorkspaceState;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range, Url};

/// The diagnostics source tag for ERC violations (vs "mcc" for parse diags).
pub const ERC_SOURCE: &str = "mcc-erc";

/// The diagnostics source tag for the external judge's rows (vs "mcc-erc"
/// for the in-process checks). Kept apart so the two faces never overwrite
/// each other in the Problems panel.
pub const ERC_EXTERNAL_SOURCE: &str = "mcc-erc-external";

/// Run the `erc` RPC and cache its violations grouped by file URI.
///
/// Returns the violation count. A failed RPC or a violation whose file is
/// neither open nor readable contributes nothing — the previous cache for the
/// untouched files survives, stale entries for files that no longer violate
/// are dropped.
pub async fn run_and_cache(state: &WorkspaceState, server: &MccServer) -> usize {
    let resp = match server.erc().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("erc RPC failed: {e} — keeping previous ERC cache");
            return state.erc.diags.iter().map(|d| d.value().len()).sum();
        }
    };

    // Regroup fresh violations by file, then swap the whole cache in one go so
    // files that no longer violate lose their rows.
    let mut fresh: std::collections::BTreeMap<Url, Vec<Diagnostic>> =
        std::collections::BTreeMap::new();
    let total = resp.violations.len();
    for v in resp.violations {
        let uri = match Url::from_file_path(&v.uri) {
            Ok(u) => u,
            Err(_) => match Url::parse(&v.uri) {
                Ok(u) => u,
                Err(_) => {
                    tracing::warn!("erc violation with unparseable uri {} — dropped", v.uri);
                    continue;
                }
            },
        };
        let Some(rope) = state.rope_for_uri(&uri) else {
            tracing::debug!(
                "erc violation in unreadable file {} — dropped",
                uri.path()
            );
            continue;
        };
        let Some(start) = crate::common::position::offset_to_position(v.pos, &rope) else {
            continue;
        };
        // mcc renders ERC anchors as a point (the violation carries no length);
        // underline to the end of the line so the squiggle is visible.
        let end = crate::common::position::line_end_position(start.line, &rope);
        let severity = match v.severity.as_str() {
            "warning" => DiagnosticSeverity::WARNING,
            "info" => DiagnosticSeverity::INFORMATION,
            "hint" => DiagnosticSeverity::HINT,
            _ => DiagnosticSeverity::ERROR,
        };
        let diag = Diagnostic::new(
            Range::new(start, end),
            Some(severity),
            Some(NumberOrString::Number(v.code as i32)),
            Some(ERC_SOURCE.into()),
            v.message,
            None,
            None,
        );
        fresh.entry(uri).or_default().push(diag);
    }

    state.erc.diags.retain(|k, _| fresh.contains_key(k));
    for (uri, diags) in fresh {
        state.erc.diags.insert(uri, diags);
    }
    total
}

/// Ask the external ERC judge and cache its verdicts grouped by file URI.
///
/// The judge addresses the board by net and node names — no file, no byte
/// offset — so the rows land on the anchor file the caller names (the file
/// whose save or build triggered the run), each at the start of the
/// document, underlined to end of line. A judge that is not named answers
/// with an account row and no verdicts: the cache empties (no stale rows
/// linger) and nothing is published, because "the families did not run" is
/// not a diagnostic about the board. Without an anchor the rows are
/// dropped with a trace — a judgement no editor surface can carry is not
/// silently turned into either a pass or a failure. Returns the verdict
/// count.
pub async fn run_external_and_cache(
    state: &WorkspaceState,
    server: &MccServer,
    anchor: Option<&Url>,
) -> usize {
    let resp = match server.erc_external().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("erc external RPC failed: {e} — keeping previous external cache");
            return state.erc.ext_diags.iter().map(|d| d.value().len()).sum();
        }
    };

    // Absence or an account-only answer: drop the cache, publish nothing.
    // A judge that refused is an RPC error above; a judge that answered
    // with rows is mapped below.
    if resp.verdicts.is_empty() {
        state.erc.ext_diags.clear();
        if let Some(absent) = resp
            .account
            .get("absent_families")
            .and_then(|a| a.as_array())
        {
            if !absent.is_empty() {
                tracing::info!(
                    "external ERC judge absent ({:?}) — the external families did not run; \
                     this is not a pass",
                    absent
                );
            }
        }
        return 0;
    }

    let Some(anchor) = anchor else {
        tracing::debug!(
            "external ERC returned {} verdicts with no anchor file to carry them — dropped",
            resp.verdicts.len()
        );
        return 0;
    };
    let Some(rope) = state.rope_for_uri(anchor) else {
        tracing::debug!(
            "external ERC verdicts anchor {} is neither open nor readable — dropped",
            anchor.path()
        );
        return 0;
    };
    let mut fresh: std::collections::BTreeMap<Url, Vec<Diagnostic>> =
        std::collections::BTreeMap::new();
    let start = tower_lsp::lsp_types::Position::new(0, 0);
    let end = crate::common::position::line_end_position(0, &rope);
    for v in &resp.verdicts {
        let diag = external_verdict_to_diagnostic(v, Range::new(start, end));
        fresh.entry(anchor.clone()).or_default().push(diag);
    }
    state.erc.ext_diags.retain(|k, _| fresh.contains_key(k));
    for (uri, diags) in fresh {
        state.erc.ext_diags.insert(uri, diags);
    }
    resp.verdicts.len()
}

/// One verdict row → one LSP diagnostic: the external source tag, the
/// code as a string (the judge speaks the central table's spelling), the
/// location prefixed into the message (the row names a net or node, not
/// a file offset), the fix hint appended.
pub fn external_verdict_to_diagnostic(v: &crate::rpc::ErcVerdict, range: Range) -> Diagnostic {
    let severity = match v.severity.as_str() {
        "warning" => DiagnosticSeverity::WARNING,
        "info" => DiagnosticSeverity::INFORMATION,
        "hint" => DiagnosticSeverity::HINT,
        _ => DiagnosticSeverity::ERROR,
    };
    let mut message = v.message.clone();
    if let Some(loc) = &v.loc {
        message = format!("[{loc}] {message}");
    }
    if let Some(hint) = &v.fix_hint {
        message = format!("{message} — {hint}");
    }
    Diagnostic::new(
        range,
        Some(severity),
        Some(NumberOrString::String(v.code.clone())),
        Some(ERC_EXTERNAL_SOURCE.into()),
        message,
        None,
        None,
    )
}

/// Re-publish parse ∪ ERC for every URI the latest run touched or that has a
/// cached parse side — the caller refreshed the ERC cache and the Problems
/// panel must follow without waiting for the next parse.
pub async fn republish_affected(
    state: &WorkspaceState,
    client: &tower_lsp::Client,
) {
    let mut uris: Vec<Url> = state.erc.diags.iter().map(|e| e.key().clone()).collect();
    for e in state.erc.last_parse.iter() {
        uris.push(e.key().clone());
    }
    uris.sort();
    uris.dedup();
    for uri in uris {
        let version = state.document_version(&uri);
        let merged = state.erc.merged_for(&uri, Vec::new());
        client.publish_diagnostics(uri, merged, version).await;
    }
}

/// Byte-offset anchor of a violation → LSP position (test helper surface).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{ErcVerdict, ErcViolation};
    use tower_lsp::lsp_types::Position;

    /// The external verdict → diagnostic mapping: the external source tag,
    /// the code as the judge's string spelling, the severity tiers, the
    /// location prefixed and the fix hint appended into the message.
    #[test]
    fn external_verdict_maps_to_lsp_diagnostic() {
        let v = ErcVerdict {
            code: "E6070".into(),
            severity: "warning".into(),
            loc: Some("VDD_3V3".into()),
            message: "the supply island folds two nets".into(),
            fix_hint: Some("name the islands apart".into()),
        };
        let range = Range::new(Position::new(0, 0), Position::new(0, 9));
        let diag = external_verdict_to_diagnostic(&v, range);
        assert_eq!(diag.source.as_deref(), Some("mcc-erc-external"));
        assert_eq!(diag.code, Some(NumberOrString::String("E6070".into())));
        assert_eq!(diag.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            diag.message,
            "[VDD_3V3] the supply island folds two nets — name the islands apart"
        );
    }

    /// Unknown severity strings collapse to ERROR, matching the in-process
    /// mapping; a row without a location or hint carries the bare message.
    #[test]
    fn external_verdict_without_location_keeps_the_bare_message() {
        let v = ErcVerdict {
            code: "E3214".into(),
            severity: "bogus".into(),
            loc: None,
            message: "a declared rail carries no pad".into(),
            fix_hint: None,
        };
        let diag = external_verdict_to_diagnostic(&v, Range::default());
        assert_eq!(diag.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diag.message, "a declared rail carries no pad");
    }

    /// Byte-offset anchor of a violation → LSP position.
    fn position_at(rope: &ropey::Rope, offset: usize) -> Option<Position> {
        crate::common::position::offset_to_position(offset, rope)
    }

    fn violation(pos: usize, uri: &str, severity: &str) -> ErcViolation {
        ErcViolation {
            code: 5003,
            severity: severity.into(),
            check: "multi_drive".into(),
            message: "net N1 is multi-driven".into(),
            net_name: "N1".into(),
            pos,
            uri: uri.into(),
        }
    }

    fn lsp_severity(severity: &str) -> DiagnosticSeverity {
        match severity {
            "warning" => DiagnosticSeverity::WARNING,
            "info" => DiagnosticSeverity::INFORMATION,
            "hint" => DiagnosticSeverity::HINT,
            _ => DiagnosticSeverity::ERROR,
        }
    }

    /// The violation → diagnostic mapping: severity tiers, source tag, code
    /// passthrough, and the byte offset landing on the right line/column with
    /// the range extending to end of line.
    #[test]
    fn violation_maps_to_lsp_diagnostic() {
        let text = "module t;\n  net N1;\n  net N2;\n";
        let rope = ropey::Rope::from_str(text);
        let start = position_at(&rope, 13).unwrap(); // the 'e' of "net" on line 2
        assert_eq!((start.line, start.character), (1, 3));
        let end = crate::common::position::line_end_position(start.line, &rope);
        assert_eq!(end.line, 1);
        assert_eq!(end.character, 9); // "  net N1;" is 9 chars

        let v = violation(13, "/tmp/x.mc", "warning");
        let diag = Diagnostic::new(
            Range::new(start, end),
            Some(lsp_severity(&v.severity)),
            Some(NumberOrString::Number(v.code as i32)),
            Some(ERC_SOURCE.into()),
            v.message,
            None,
            None,
        );
        assert_eq!(diag.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(diag.source.as_deref(), Some("mcc-erc"));
        assert_eq!(diag.code, Some(NumberOrString::Number(5003)));
    }

    /// Unknown severity strings collapse to ERROR, matching the parse-diag
    /// convention in parse_and_publish.
    #[test]
    fn unknown_severity_is_error() {
        assert_eq!(lsp_severity("bogus"), DiagnosticSeverity::ERROR);
        assert_eq!(lsp_severity(""), DiagnosticSeverity::ERROR);
        assert_eq!(lsp_severity("error"), DiagnosticSeverity::ERROR);
        assert_eq!(lsp_severity("hint"), DiagnosticSeverity::HINT);
    }
}
