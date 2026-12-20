// SPDX-License-Identifier: AGPL-3.0-only
//! M12 skin-agnostic scene projections: multimodal QoE scorecards (`#443`),
//! Parametric CAD DFM scorecards (`#447`), cryptographic `C2PA`/`AudioSeal`/`WAM`
//! provenance badges (`#448`), and split-conformal CI stage-duration prediction
//! intervals (`#448`).
//!
//! Every component uses canonical `mu_console_theme::scene` primitives so
//! `HtmlCoreSkin` and `WireframeSkin` render identical semantics, APCA-compliant
//! tones, and zero-clipping layouts across desktop and mobile viewports.

use mu_console_protocol::{
    format_milli_u32, AuthState, CadCheckVerdict, CadDfmScorecard, ConformalStageInterval,
    MediaProvenanceBadge, ProvenanceVerdict, QoeMetricStatus, QoeScorecard, ViewModel,
};
use mu_console_theme::scene::{
    ActionControl, KeyValueEntry, KeyValueList, SceneComponent, SceneSection, TableCell,
    TableColumn, TableGrid, TableRow,
};
use mu_console_theme::skin::SemanticTone;

fn qoe_tone(status: QoeMetricStatus) -> SemanticTone {
    match status {
        QoeMetricStatus::Pass => SemanticTone::Pass,
        QoeMetricStatus::Warn => SemanticTone::Warn,
        QoeMetricStatus::Fail => SemanticTone::Fail,
        QoeMetricStatus::Unknown => SemanticTone::Neutral,
    }
}

fn cad_tone(verdict: CadCheckVerdict) -> SemanticTone {
    match verdict {
        CadCheckVerdict::Pass => SemanticTone::Pass,
        CadCheckVerdict::Warn => SemanticTone::Warn,
        CadCheckVerdict::Fail => SemanticTone::Fail,
        CadCheckVerdict::NotApplicable => SemanticTone::Neutral,
    }
}

fn cad_label(verdict: CadCheckVerdict) -> &'static str {
    match verdict {
        CadCheckVerdict::Pass => "PASS",
        CadCheckVerdict::Warn => "WARN",
        CadCheckVerdict::Fail => "FAIL",
        CadCheckVerdict::NotApplicable => "N/A",
    }
}

fn provenance_tone(verdict: ProvenanceVerdict) -> SemanticTone {
    match verdict {
        ProvenanceVerdict::Verified => SemanticTone::Pass,
        ProvenanceVerdict::Tampered => SemanticTone::Fail,
        ProvenanceVerdict::Unknown => SemanticTone::Warn,
    }
}

fn has_cad_folio(auth: &AuthState, required: &str) -> bool {
    auth.active_policies
        .iter()
        .any(|p| p == required || p == "mr:cad.*" || p == "mr:*")
}

/// Format an optional milli-scaled `u32` metric or `"—"` when absent.
#[must_use]
pub fn fmt_opt_milli(val: Option<u32>, decimals: u32, suffix: &str) -> String {
    val.map_or_else(
        || "—".to_owned(),
        |v| format!("{}{suffix}", format_milli_u32(v, decimals)),
    )
}

/// Build the compact QoE Observatory scorecard section (`#443`).
#[must_use]
pub fn build_qoe_scorecards_section(view: Option<&ViewModel>, area_slug: &str) -> SceneSection {
    let cards: &[QoeScorecard] = view.map_or(&[], |v| v.qoe_scorecards.as_slice());
    let mut rows = Vec::with_capacity(cards.len());
    let mut alert_entries = Vec::new();

    for c in cards {
        let tone = qoe_tone(c.overall);
        let audio_cell = format!(
            "MOS {} · Aes {}",
            fmt_opt_milli(c.audio_mos_milli, 2, ""),
            fmt_opt_milli(c.audio_aesthetics_milli, 2, "")
        );
        let visual_cell = format!(
            "{} · LPIPS {}",
            fmt_opt_milli(c.visual_fps_milli, 1, " fps"),
            fmt_opt_milli(c.lpips_milli, 3, "")
        );
        let vitals_cell = format!(
            "LCP {} · INP {} · CLS {}",
            c.lcp_ms
                .map_or_else(|| "—".to_owned(), |v| format!("{v}ms")),
            c.inp_ms
                .map_or_else(|| "—".to_owned(), |v| format!("{v}ms")),
            fmt_opt_milli(c.cls_milli, 3, "")
        );
        rows.push(TableRow {
            id: format!("qoe-row-{area_slug}-{}", c.scorecard_id),
            tone,
            cells: vec![
                TableCell {
                    text: c.service.clone(),
                    tone: SemanticTone::Neutral,
                    signal: None,
                    mono: true,
                    action: None,
                },
                TableCell {
                    text: format!("{:?}", c.domain),
                    tone,
                    signal: None,
                    mono: false,
                    action: None,
                },
                TableCell {
                    text: audio_cell,
                    tone: SemanticTone::Neutral,
                    signal: None,
                    mono: true,
                    action: None,
                },
                TableCell {
                    text: visual_cell,
                    tone: SemanticTone::Neutral,
                    signal: None,
                    mono: true,
                    action: None,
                },
                TableCell {
                    text: vitals_cell,
                    tone,
                    signal: None,
                    mono: true,
                    action: None,
                },
            ],
            row_action: None,
        });

        for alert in &c.alerts {
            alert_entries.push(KeyValueEntry {
                key: format!("{:?} ({}x)", alert.kind, alert.count),
                value: if alert.message.is_empty() {
                    c.service.clone()
                } else {
                    alert.message.clone()
                },
                detail: Some(format!("area={}", alert.area.slug())),
                tone: qoe_tone(alert.severity),
                mono: true,
                action: None,
            });
        }
    }

    let mut sec = SceneSection::new(
        format!("sec-qoe-{area_slug}"),
        "Multimodal QoE Scorecards & Web Vitals",
    )
    .with_component(SceneComponent::TableGrid(TableGrid {
        id: format!("qoe-grid-{area_slug}"),
        title: "QoE Observatory".into(),
        columns: vec![
            TableColumn {
                key: "svc".into(),
                label: "Service".into(),
                numeric: false,
            },
            TableColumn {
                key: "domain".into(),
                label: "Domain".into(),
                numeric: false,
            },
            TableColumn {
                key: "audio".into(),
                label: "Audio MOS / Aes".into(),
                numeric: false,
            },
            TableColumn {
                key: "visual".into(),
                label: "Visual FPS / LPIPS".into(),
                numeric: false,
            },
            TableColumn {
                key: "vitals".into(),
                label: "Web Vitals (LCP/INP/CLS)".into(),
                numeric: false,
            },
        ],
        rows,
        empty_message: Some("No QoE scorecards reported yet.".into()),
        pagination: None,
    }));

    if !alert_entries.is_empty() {
        sec = sec.with_component(SceneComponent::KeyValueList(KeyValueList {
            id: format!("qoe-alerts-{area_slug}"),
            title: "UX Friction & Stall Alerts".into(),
            entries: alert_entries,
        }));
    }

    sec
}

/// Build the Parametric CAD DFM pass/fail scorecard section (`#447`).
///
/// Pass `allow_actions = false` in strictly read-only views (`ModelRunner`)
/// and `allow_actions = true` in `Registry`, where write actions remain gated
/// on `mr:cad.*` / `card.required_folio`.
#[must_use]
pub fn build_cad_dfm_section(
    view: Option<&ViewModel>,
    auth: &AuthState,
    area_slug: &str,
    allow_actions: bool,
) -> SceneSection {
    let cards: &[CadDfmScorecard] = view.map_or(&[], |v| v.cad_dfm_scorecards.as_slice());
    let rows: Vec<TableRow> = cards
        .iter()
        .map(|card| {
            let tone = cad_tone(card.overall);
            let exts: Vec<&str> = card.artifacts.iter().map(|a| a.kind.ext()).collect();
            let lineage = if exts.is_empty() {
                card.revision.clone()
            } else {
                format!("{} ({})", card.revision, exts.join("/"))
            };
            let manifold_str = format!(
                "{} · {}w",
                if card.manifold {
                    "Manifold"
                } else {
                    "Non-manifold"
                },
                card.warning_count
            );
            let geometry_str = format!(
                "wall {}mm · ovh {}°",
                format_milli_u32(card.min_wall_um, 2),
                card.max_overhang_deg
            );
            let hinge_str = if card.hinge_verdicts.is_empty() {
                format!("thread {}", cad_label(card.thread_verdict))
            } else {
                let parts: Vec<String> = card
                    .hinge_verdicts
                    .iter()
                    .map(|h| format!("{}°:{}", h.angle_deg, cad_label(h.verdict)))
                    .collect();
                format!(
                    "{} · thr:{}",
                    parts.join(" "),
                    cad_label(card.thread_verdict)
                )
            };
            let diff_str = card.stl_diff.as_ref().map_or_else(
                || "—".to_owned(),
                |d| {
                    format!(
                        "{}→{} (+{} / -{} mm³ · {}um)",
                        d.base_revision,
                        d.head_revision,
                        d.added_volume_mm3_milli / 1_000,
                        d.removed_volume_mm3_milli / 1_000,
                        d.max_deviation_um
                    )
                },
            );
            let row_action = if allow_actions {
                let allowed = has_cad_folio(auth, &card.required_folio);
                Some(
                    ActionControl::new(
                        format!("cad-dfm-rerun:{}", card.part_id),
                        "Re-verify DFM",
                        format!("cad-dfm-rerun:{}", card.part_id),
                    )
                    .disabled(!allowed)
                    .with_tone(if allowed {
                        SemanticTone::Info
                    } else {
                        SemanticTone::Neutral
                    }),
                )
            } else {
                None
            };

            TableRow {
                id: format!("cad-dfm-row-{area_slug}-{}-{}", card.part_id, card.revision),
                tone,
                cells: vec![
                    TableCell {
                        text: format!("{} [{}]", card.display_name, lineage),
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: manifold_str,
                        tone,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: geometry_str,
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: hinge_str,
                        tone,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: diff_str,
                        tone: card
                            .stl_diff
                            .as_ref()
                            .map_or(SemanticTone::Neutral, |d| cad_tone(d.verdict)),
                        signal: None,
                        mono: true,
                        action: None,
                    },
                ],
                row_action,
            }
        })
        .collect();

    SceneSection::new(
        format!("sec-cad-dfm-{area_slug}"),
        "Parametric CAD DFM Scorecards",
    )
    .with_component(SceneComponent::TableGrid(TableGrid {
        id: format!("cad-dfm-grid-{area_slug}"),
        title: "OpenSCAD / STEP / STL / 3MF Lineage & DFM Checks".into(),
        columns: vec![
            TableColumn {
                key: "part".into(),
                label: "Part & vXX Lineage".into(),
                numeric: false,
            },
            TableColumn {
                key: "manifold".into(),
                label: "Manifold / Warn".into(),
                numeric: false,
            },
            TableColumn {
                key: "geom".into(),
                label: "Wall / Overhang".into(),
                numeric: false,
            },
            TableColumn {
                key: "hinge".into(),
                label: "Hinge (0/45/90°) / Thread".into(),
                numeric: false,
            },
            TableColumn {
                key: "diff".into(),
                label: "STL Diff".into(),
                numeric: false,
            },
        ],
        rows,
        empty_message: Some("No Parametric CAD DFM scorecards reported yet.".into()),
        pagination: None,
    }))
}

/// Build the cryptographic `C2PA` / `AudioSeal` / `WAM` provenance badges section (`#448`).
#[must_use]
pub fn build_provenance_badges_section(view: Option<&ViewModel>, area_slug: &str) -> SceneSection {
    let badges: &[MediaProvenanceBadge] = view.map_or(&[], |v| v.provenance_badges.as_slice());
    let rows: Vec<TableRow> = badges
        .iter()
        .map(|b| {
            let tone = provenance_tone(b.verdict);
            let conf = b.confidence_bp.map_or_else(
                || "—".to_owned(),
                |bp| format!("{}.{}%", bp / 100, bp % 100),
            );
            TableRow {
                id: format!("prov-row-{area_slug}-{}", b.asset_id),
                tone,
                cells: vec![
                    TableCell {
                        text: b.label.clone(),
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: false,
                        action: None,
                    },
                    TableCell {
                        text: b.scheme.label().to_owned(),
                        tone: SemanticTone::Info,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: b.verdict.label().to_owned(),
                        tone,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: b.signer.clone().unwrap_or_else(|| "unsigned".to_owned()),
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: conf,
                        tone,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                ],
                row_action: None,
            }
        })
        .collect();

    SceneSection::new(
        format!("sec-provenance-{area_slug}"),
        "Media Provenance Verification (C2PA / AudioSeal / WAM)",
    )
    .with_component(SceneComponent::TableGrid(TableGrid {
        id: format!("provenance-grid-{area_slug}"),
        title: "Authenticity Badges".into(),
        columns: vec![
            TableColumn {
                key: "asset".into(),
                label: "Asset".into(),
                numeric: false,
            },
            TableColumn {
                key: "scheme".into(),
                label: "Scheme".into(),
                numeric: false,
            },
            TableColumn {
                key: "verdict".into(),
                label: "Status".into(),
                numeric: false,
            },
            TableColumn {
                key: "signer".into(),
                label: "Signer".into(),
                numeric: false,
            },
            TableColumn {
                key: "conf".into(),
                label: "Confidence".into(),
                numeric: true,
            },
        ],
        rows,
        empty_message: Some("No media provenance badges reported yet.".into()),
        pagination: None,
    }))
}

/// Build the split-conformal stage-duration prediction intervals section (`#448`).
#[must_use]
pub fn build_conformal_intervals_section(
    view: Option<&ViewModel>,
    area_slug: &str,
) -> SceneSection {
    let intervals: &[ConformalStageInterval] =
        view.map_or(&[], |v| v.conformal_intervals.as_slice());
    let rows: Vec<TableRow> = intervals
        .iter()
        .map(|iv| {
            let tone = if iv.anomalous_runtime {
                SemanticTone::Warn
            } else {
                SemanticTone::Info
            };
            TableRow {
                id: format!("conformal-row-{area_slug}-{}-{}", iv.job_id, iv.stage_id),
                tone,
                cells: vec![
                    TableCell {
                        text: format!("#{}", iv.job_id),
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: format!("{}/{}", iv.repo.owner, iv.repo.repo),
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: iv.stage_id.clone(),
                        tone: SemanticTone::Neutral,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: iv.format_interval(),
                        tone,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                    TableCell {
                        text: if iv.anomalous_runtime {
                            format!("ANOMALY (n={})", iv.calibration_samples)
                        } else {
                            format!("n={}", iv.calibration_samples)
                        },
                        tone,
                        signal: None,
                        mono: true,
                        action: None,
                    },
                ],
                row_action: None,
            }
        })
        .collect();

    SceneSection::new(
        format!("sec-conformal-{area_slug}"),
        "Conformal Stage-Duration Intervals",
    )
    .with_component(SceneComponent::TableGrid(TableGrid {
        id: format!("conformal-grid-{area_slug}"),
        title: "(1 - alpha) Split-Conformal ETA Bounds".into(),
        columns: vec![
            TableColumn {
                key: "job".into(),
                label: "Job".into(),
                numeric: false,
            },
            TableColumn {
                key: "repo".into(),
                label: "Repository".into(),
                numeric: false,
            },
            TableColumn {
                key: "stage".into(),
                label: "Stage".into(),
                numeric: false,
            },
            TableColumn {
                key: "interval".into(),
                label: "Prediction Interval".into(),
                numeric: false,
            },
            TableColumn {
                key: "samples".into(),
                label: "Calibration / State".into(),
                numeric: false,
            },
        ],
        rows,
        empty_message: Some("No conformal stage-duration intervals reported yet.".into()),
        pagination: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mu_console_protocol::{
        Area, CadClearanceVerdict, CadFileKind, CadRevisionArtifact, CadStlDiffSummary,
        ProvenanceScheme, QoeAlert, QoeAlertKind, QoeDomain, RepoId,
    };
    use mu_console_theme::html::HtmlCoreSkin;
    use mu_console_theme::scene::{ConsoleScene, SceneRenderer, SceneViewport};
    use mu_console_theme::wireframe::WireframeSkin;

    #[test]
    fn renders_provenance_badge_states_and_conformal_interval_across_both_skins() {
        let vm = ViewModel {
            provenance_badges: vec![
                MediaProvenanceBadge {
                    asset_id: "a1".into(),
                    label: "clip-1.wav".into(),
                    scheme: ProvenanceScheme::AudioSeal,
                    verdict: ProvenanceVerdict::Verified,
                    signer: Some("signer-a".into()),
                    confidence_bp: Some(9_850),
                    verified_at_ms: 1,
                },
                MediaProvenanceBadge {
                    asset_id: "a2".into(),
                    label: "frame-2.png".into(),
                    scheme: ProvenanceScheme::C2pa,
                    verdict: ProvenanceVerdict::Tampered,
                    signer: None,
                    confidence_bp: Some(1_200),
                    verified_at_ms: 2,
                },
                MediaProvenanceBadge {
                    asset_id: "a3".into(),
                    label: "tile-3.png".into(),
                    scheme: ProvenanceScheme::Wam,
                    verdict: ProvenanceVerdict::Unknown,
                    signer: None,
                    confidence_bp: None,
                    verified_at_ms: 3,
                },
            ],
            conformal_intervals: vec![ConformalStageInterval {
                job_id: 99,
                repo: RepoId::new("LMA1980", "mu-console"),
                stage_id: "test-check".into(),
                alpha_bp: 1_000,
                lower_secs: 40,
                median_secs: 70,
                upper_secs: 110,
                calibration_samples: 48,
                anomalous_runtime: true,
            }],
            ..ViewModel::default()
        };

        let mut scene = ConsoleScene::new("model-runner", "Model Runner");
        scene
            .sections
            .push(build_provenance_badges_section(Some(&vm), "mr"));
        scene
            .sections
            .push(build_conformal_intervals_section(Some(&vm), "mr"));

        let vp = SceneViewport::new(1280.0, 800.0);
        let html = HtmlCoreSkin.render_scene(&scene, vp);
        assert!(html.contains("AudioSeal") && html.contains("Verified"));
        assert!(html.contains("C2PA") && html.contains("Tampered"));
        assert!(html.contains("WAM") && html.contains("Unknown"));
        assert!(html.contains("90%: 40s-110s (p50 70s)"));

        let svg = WireframeSkin.render_scene(&scene, vp);
        assert!(svg.contains("AudioSeal") && svg.contains("Verified"));
        assert!(svg.contains("Tampered") && svg.contains("Unknown"));
        assert!(svg.contains("90%: 40s-110s (p50 70s)"));
    }

    #[test]
    fn renders_populated_and_empty_qoe_and_cad_dfm_cards_across_both_skins() {
        let vm = ViewModel {
            qoe_scorecards: vec![QoeScorecard {
                scorecard_id: "q1".into(),
                service: "media-synth".into(),
                domain: QoeDomain::Audio,
                audio_mos_milli: Some(4_320),
                audio_aesthetics_milli: Some(4_150),
                visual_fps_milli: Some(59_800),
                lpips_milli: Some(42),
                lcp_ms: Some(1_120),
                inp_ms: Some(48),
                cls_milli: Some(12),
                alerts: vec![QoeAlert {
                    id: "al-1".into(),
                    kind: QoeAlertKind::RageClick,
                    area: Area::Observability,
                    count: 3,
                    severity: QoeMetricStatus::Warn,
                    message: "Rapid retries on filter pill".into(),
                    observed_at_ms: 10,
                }],
                overall: QoeMetricStatus::Warn,
                ..QoeScorecard::default()
            }],
            cad_dfm_scorecards: vec![CadDfmScorecard {
                part_id: "hinge-01".into(),
                display_name: "Blade Hinge".into(),
                revision: "v04".into(),
                manifold: true,
                warning_count: 0,
                min_wall_um: 1_600,
                max_overhang_deg: 42,
                hinge_verdicts: vec![
                    CadClearanceVerdict {
                        angle_deg: 0,
                        clearance_um: 250,
                        intersections: 0,
                        verdict: CadCheckVerdict::Pass,
                    },
                    CadClearanceVerdict {
                        angle_deg: 45,
                        clearance_um: 240,
                        intersections: 0,
                        verdict: CadCheckVerdict::Pass,
                    },
                    CadClearanceVerdict {
                        angle_deg: 90,
                        clearance_um: 220,
                        intersections: 0,
                        verdict: CadCheckVerdict::Pass,
                    },
                ],
                thread_verdict: CadCheckVerdict::Pass,
                artifacts: vec![
                    CadRevisionArtifact {
                        revision: "v04".into(),
                        kind: CadFileKind::Scad,
                        sha256: "abc".into(),
                        bytes: 1200,
                    },
                    CadRevisionArtifact {
                        revision: "v04".into(),
                        kind: CadFileKind::ThreeMf,
                        sha256: "def".into(),
                        bytes: 4800,
                    },
                ],
                stl_diff: Some(CadStlDiffSummary {
                    base_revision: "v03".into(),
                    head_revision: "v04".into(),
                    added_volume_mm3_milli: 2_500,
                    removed_volume_mm3_milli: 1_000,
                    max_deviation_um: 150,
                    verdict: CadCheckVerdict::Pass,
                }),
                overall: CadCheckVerdict::Pass,
                ..CadDfmScorecard::default()
            }],
            ..ViewModel::default()
        };

        let mut populated = ConsoleScene::new("model-runner", "Model Runner");
        populated
            .sections
            .push(build_qoe_scorecards_section(Some(&vm), "mr"));
        populated.sections.push(build_cad_dfm_section(
            Some(&vm),
            &AuthState::default(),
            "mr",
            false,
        ));
        let vp_desk = SceneViewport::new(1280.0, 800.0);
        let vp_mob = SceneViewport::new(375.0, 667.0);
        let html_pop = HtmlCoreSkin.render_scene(&populated, vp_desk);
        assert!(html_pop.contains("4.32") && html_pop.contains("59.8 fps"));
        assert!(html_pop.contains("Blade Hinge") && html_pop.contains("v04 (scad/3mf)"));
        assert!(html_pop.contains("0°:PASS 45°:PASS 90°:PASS"));

        let mut empty = ConsoleScene::new("repository", "Registry");
        empty
            .sections
            .push(build_qoe_scorecards_section(None, "obs"));
        empty.sections.push(build_cad_dfm_section(
            None,
            &AuthState::default(),
            "reg",
            true,
        ));
        let html_empty = HtmlCoreSkin.render_scene(&empty, vp_mob);
        assert!(html_empty.contains("No QoE scorecards reported yet."));
        assert!(html_empty.contains("No Parametric CAD DFM scorecards reported yet."));

        let svg_empty_desk = WireframeSkin.render_scene(&empty, vp_desk);
        assert!(
            svg_empty_desk.contains("data-component-id=\"qoe-grid-obs\"")
                && svg_empty_desk.contains("QoE Observatory")
                && svg_empty_desk.contains("data-component-id=\"cad-dfm-grid-reg\"")
        );

        let svg_empty_mob = WireframeSkin.render_scene(&empty, vp_mob);
        assert!(
            svg_empty_mob.contains("<svg")
                && svg_empty_mob.contains("data-component-id=\"qoe-grid-obs\"")
                && svg_empty_mob.contains("data-component-id=\"cad-dfm-grid-reg\"")
        );
    }

    #[test]
    fn accessibility_prefs_persist_and_live_region_throttles() {
        let mut st = crate::state::ConsoleState::new();
        let prefs = mu_console_protocol::AccessibilityPrefs::open_dyslexic_preset(true);
        let cmd = st.set_accessibility_prefs(prefs.clone());
        assert_eq!(st.font, mu_console_protocol::CrtFont::OpenDyslexic);
        assert!(st.lazy_dyslexic_loaded);
        assert!(st.prefs_dirty);
        assert_eq!(
            cmd,
            mu_console_protocol::UiCommand::SetAccessibilityPrefs(prefs)
        );

        assert!(st.announce_polite_throttled("Deployment started", 1_000));
        assert_eq!(st.aria_polite, "Deployment started");
        assert!(!st.announce_polite_throttled("Spam update", 1_500));
        assert_eq!(st.aria_polite, "Deployment started");
        assert!(st.announce_polite_throttled("Deployment passed", 3_500));
        assert_eq!(st.aria_polite, "Deployment passed");
    }
}
