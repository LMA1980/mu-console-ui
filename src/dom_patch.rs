// SPDX-License-Identifier: AGPL-3.0-only
//! Surgical DOM patch planner for [`HtmlCoreSkin`](mu_console_theme::html::HtmlCoreSkin)
//! scene renders, plus the shared background-repaint deferral guard.
//!
//! Decomposes the markup emitted by `HtmlCoreSkin::render_scene_with_dialog`
//! (`.mu-console-scene` with `header.mu-scene-header`, optional
//! `nav.mu-subview-nav`, `main.mu-scene-main` holding `.mu-banner[data-banner-id]`
//! and `.mu-scene-grid` -> `section.mu-section[data-section-id]` -> optional
//! `header.mu-section-header`, optional `.mu-sparkline-grid`,
//! `[data-component-id]`, optional `nav.mu-pagination`, optional
//! `footer.mu-scene-footer`, and optional trailing `<dialog id="...">`).
//!
//! Because `HtmlCoreSkin` emits HTML5 boolean attributes (`disabled`, `open`)
//! and void elements (`<input ...>`), markup is normalized to XML 1.0 with an
//! exact byte-offset map before parsing via [`roxmltree::Document::parse`];
//! emitted patch slices are sliced directly from the original HTML5 string.

use roxmltree::{Document, Node};

use crate::components::strip_lease_timer_values;

const HTML_VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Return `true` when a background worker repaint should be deferred to avoid
/// tearing down an in-progress pointer gesture or active text selection.
#[must_use]
pub const fn should_defer_background_repaint(
    pointer_press_active: bool,
    has_text_selection: bool,
) -> bool {
    pointer_press_active || has_text_selection
}

/// Atomic DOM mutation emitted by [`diff_html_scenes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomPatchOp {
    ReplaceOuterHtml { selector: String, html: String },
    ReplaceInnerHtml { selector: String, html: String },
    Remove { selector: String },
    InsertAdjacentHtmlEnd { selector: String, html: String },
}

/// Patch plan comparing a previously mounted scene render against the next render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScenePatchPlan {
    NoOp,
    Patch(Vec<DomPatchOp>),
    ReplaceDashboard,
}

/// Return `true` when applying `plan` may replace the `obs-logs-viewer` DOM node
/// and therefore warrants capturing/restoring its scroll anchor.
#[must_use]
pub fn plan_touches_obs_logs(plan: &ScenePatchPlan) -> bool {
    match plan {
        ScenePatchPlan::NoOp => false,
        ScenePatchPlan::ReplaceDashboard => true,
        ScenePatchPlan::Patch(ops) => ops.iter().any(|op| {
            let sel = match op {
                DomPatchOp::ReplaceOuterHtml { selector, .. }
                | DomPatchOp::ReplaceInnerHtml { selector, .. }
                | DomPatchOp::Remove { selector }
                | DomPatchOp::InsertAdjacentHtmlEnd { selector, .. } => selector.as_str(),
            };
            sel.contains("obs-logs-viewer")
                || sel == r#"section.mu-section[data-section-id="sec-observe"]"#
                || sel == ".mu-scene-grid"
                || sel == "main.mu-scene-main"
        }),
    }
}

#[derive(Debug, Clone)]
struct ParsedHeader {
    open_tag: String,
    outer_html: String,
    brand_html: Option<String>,
    area_nav_html: Option<String>,
    selector_slot: Option<(&'static str, String)>,
    status_lamps_html: Option<String>,
    header_actions_html: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedSection {
    id: String,
    open_tag: String,
    outer_html: String,
    inner_html: String,
    head_html: Option<String>,
    components: Vec<(String, String)>,
    sparkline_grid_ids: Vec<String>,
    sparkline_grid_inner_html: Option<String>,
    has_mixed_sparklines: bool,
    pagination_html: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedScene {
    area: String,
    subview: String,
    viewport: String,
    header: ParsedHeader,
    subview_nav_html: Option<String>,
    banners: Vec<(String, String)>,
    main_outer_html: String,
    grid_outer_html: Option<String>,
    sections: Vec<ParsedSection>,
    footer_html: Option<String>,
    dialog: Option<(String, String)>,
}

fn is_html_void_element(tag: &str) -> bool {
    HTML_VOID_ELEMENTS
        .iter()
        .any(|v| v.eq_ignore_ascii_case(tag))
}

fn has_class(node: Node<'_, '_>, class_name: &str) -> bool {
    node.attribute("class")
        .is_some_and(|c| c.split_whitespace().any(|t| t == class_name))
}

fn escape_css_attr(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

fn norm_eq(a: &str, b: &str) -> bool {
    a == b || strip_lease_timer_values(a) == strip_lease_timer_values(b)
}

fn has_unique_ids(ids: &[&str]) -> bool {
    for (idx, id) in ids.iter().enumerate() {
        if ids[idx + 1..].contains(id) {
            return false;
        }
    }
    true
}

/// Normalize HTML5 boolean attributes (`disabled`, `open`) and void tags (`<input ...>`)
/// into XML 1.0 wrapped inside `<root>...</root>`, tracking exact byte offsets from
/// normalized XML byte indices back into `html`.
fn normalize_html_to_xml(html: &str) -> (String, Vec<usize>) {
    let bytes = html.as_bytes();
    let mut xml = String::with_capacity(html.len() + 64);
    let mut map = Vec::with_capacity(html.len() + 65);

    let open_root = "<root>";
    xml.push_str(open_root);
    map.resize(open_root.len(), 0);

    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                map.push(i);
                i += 1;
            }
            xml.push_str(&html[start..i]);
            continue;
        }

        // Comment: <!-- ... -->
        if bytes[i..].starts_with(b"<!--") {
            let start = i;
            let end = html[i..].find("-->").map_or(bytes.len(), |rel| i + rel + 3);
            for pos in start..end {
                map.push(pos);
            }
            xml.push_str(&html[start..end]);
            i = end;
            continue;
        }

        // Closing tag, declaration, or processing instruction: copy verbatim through '>'.
        if i + 1 < bytes.len() && matches!(bytes[i + 1], b'/' | b'!' | b'?') {
            let start = i;
            let end = html[i..].find('>').map_or(bytes.len(), |rel| i + rel + 1);
            for pos in start..end {
                map.push(pos);
            }
            xml.push_str(&html[start..end]);
            i = end;
            continue;
        }

        // Start tag `<name ...>`
        map.push(i);
        xml.push('<');
        i += 1;

        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            map.push(i);
            i += 1;
        }
        let tag_name = &html[name_start..i];
        xml.push_str(tag_name);
        if tag_name.is_empty() {
            continue;
        }
        let is_void = is_html_void_element(tag_name);
        let mut saw_slash = false;

        while i < bytes.len() {
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                map.push(i);
                i += 1;
            }
            if i > ws_start {
                xml.push_str(&html[ws_start..i]);
            }
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'>' {
                if is_void && !saw_slash {
                    xml.push('/');
                    map.push(i);
                }
                xml.push('>');
                map.push(i);
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                saw_slash = true;
                xml.push('/');
                map.push(i);
                i += 1;
                continue;
            }

            // Attribute name
            saw_slash = false;
            let attr_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'/'
                && bytes[i] != b'>'
            {
                map.push(i);
                i += 1;
            }
            xml.push_str(&html[attr_start..i]);

            let mut look = i;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && bytes[look] == b'=' {
                for pos in i..=look {
                    map.push(pos);
                }
                xml.push_str(&html[i..=look]);
                i = look + 1;

                let vws_start = i;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    map.push(i);
                    i += 1;
                }
                if i > vws_start {
                    xml.push_str(&html[vws_start..i]);
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i];
                    let val_start = i;
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    for pos in val_start..i {
                        map.push(pos);
                    }
                    xml.push_str(&html[val_start..i]);
                } else {
                    let val_start = i;
                    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                    xml.push('"');
                    map.push(val_start);
                    for pos in val_start..i {
                        map.push(pos);
                    }
                    xml.push_str(&html[val_start..i]);
                    xml.push('"');
                    map.push(i);
                }
            } else {
                // HTML5 boolean attribute (e.g. `disabled`, `open`) -> `=""`
                xml.push_str(r#"="""#);
                map.resize(map.len() + 3, i);
            }
        }
    }

    let close_root = "</root>";
    xml.push_str(close_root);
    map.resize(map.len() + close_root.len(), bytes.len());
    map.push(bytes.len());
    (xml, map)
}

fn orig_slice<'a>(html: &'a str, map: &[usize], node: Node<'_, '_>) -> &'a str {
    let range = node.range();
    let start = map[range.start];
    let end = map[range.end];
    &html[start..end]
}

fn extract_open_tag(outer: &str) -> &str {
    let bytes = outer.as_bytes();
    let mut i = 0_usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return &outer[..=i],
            None => {}
        }
        i += 1;
    }
    outer
}

fn extract_inner_html(outer: &str) -> &str {
    let open = extract_open_tag(outer);
    if open.len() >= outer.len() {
        return "";
    }
    let Some(close_start) = outer.rfind("</") else {
        return "";
    };
    if close_start < open.len() {
        return "";
    }
    &outer[open.len()..close_start]
}

fn parse_header(html: &str, map: &[usize], node: Node<'_, '_>) -> ParsedHeader {
    let outer = orig_slice(html, map, node);
    let open_tag = extract_open_tag(outer).to_owned();
    let mut brand_html = None;
    let mut area_nav_html = None;
    let mut selector_slot = None;
    let mut status_lamps_html = None;
    let mut header_actions_html = None;

    for child in node.children().filter(Node::is_element) {
        let slice = orig_slice(html, map, child).to_owned();
        if has_class(child, "mu-scene-brand") {
            brand_html = Some(slice);
        } else if child.tag_name().name() == "nav" && has_class(child, "mu-area-nav") {
            area_nav_html = Some(slice);
        } else if has_class(child, "mu-repo-selector") {
            selector_slot = Some((".mu-repo-selector", slice));
        } else if has_class(child, "mu-app-selector") {
            selector_slot = Some((".mu-app-selector", slice));
        } else if has_class(child, "mu-status-lamps") {
            status_lamps_html = Some(slice);
        } else if has_class(child, "mu-header-actions") {
            header_actions_html = Some(slice);
        }
    }

    ParsedHeader {
        open_tag,
        outer_html: outer.to_owned(),
        brand_html,
        area_nav_html,
        selector_slot,
        status_lamps_html,
        header_actions_html,
    }
}

fn parse_section(html: &str, map: &[usize], node: Node<'_, '_>) -> Option<ParsedSection> {
    let id = node.attribute("data-section-id")?.to_owned();
    let outer = orig_slice(html, map, node);
    let open_tag = extract_open_tag(outer).to_owned();
    let inner_html = extract_inner_html(outer).to_owned();

    let mut head_html = None;
    let mut components = Vec::new();
    let mut sparkline_grid_ids = Vec::new();
    let mut sparkline_grid_count = 0_usize;
    let mut sparkline_grid_inner_html = None;
    let mut non_sparkline_count = 0_usize;
    let mut pagination_html = None;

    for child in node.children().filter(Node::is_element) {
        if child.tag_name().name() == "header" && has_class(child, "mu-section-header") {
            head_html = Some(orig_slice(html, map, child).to_owned());
        } else if has_class(child, "mu-sparkline-grid") {
            sparkline_grid_count += 1;
            let grid_outer = orig_slice(html, map, child);
            sparkline_grid_inner_html = Some(extract_inner_html(grid_outer).to_owned());
            for card in child.children().filter(Node::is_element) {
                if let Some(cid) = card.attribute("data-component-id") {
                    sparkline_grid_ids.push(cid.to_owned());
                    components.push((cid.to_owned(), orig_slice(html, map, card).to_owned()));
                }
            }
        } else if child.tag_name().name() == "nav" && has_class(child, "mu-pagination") {
            pagination_html = Some(orig_slice(html, map, child).to_owned());
        } else if let Some(cid) = child.attribute("data-component-id") {
            non_sparkline_count += 1;
            components.push((cid.to_owned(), orig_slice(html, map, child).to_owned()));
        }
    }

    let has_mixed_sparklines =
        sparkline_grid_count > 1 || (sparkline_grid_count == 1 && non_sparkline_count > 0);

    Some(ParsedSection {
        id,
        open_tag,
        outer_html: outer.to_owned(),
        inner_html,
        head_html,
        components,
        sparkline_grid_ids,
        sparkline_grid_inner_html,
        has_mixed_sparklines,
        pagination_html,
    })
}

fn parse_scene(html: &str) -> Option<ParsedScene> {
    if html.trim().is_empty() {
        return None;
    }
    let (xml, map) = normalize_html_to_xml(html);
    let doc = Document::parse(&xml).ok()?;
    let root = doc.root_element();

    let mut scene_node = None;
    let mut dialog = None;
    for child in root.children().filter(Node::is_element) {
        if has_class(child, "mu-console-scene") {
            scene_node = Some(child);
        } else if child.tag_name().name() == "dialog" {
            let id = child.attribute("id")?.to_owned();
            dialog = Some((id, orig_slice(html, &map, child).to_owned()));
        }
    }
    let scene = scene_node?;
    let area = scene.attribute("data-area")?.to_owned();
    let subview = scene.attribute("data-subview").unwrap_or("").to_owned();
    let viewport = scene.attribute("data-viewport").unwrap_or("").to_owned();

    let mut header = None;
    let mut subview_nav_html = None;
    let mut main_node = None;
    let mut footer_html = None;

    for child in scene.children().filter(Node::is_element) {
        if child.tag_name().name() == "header" && has_class(child, "mu-scene-header") {
            header = Some(parse_header(html, &map, child));
        } else if child.tag_name().name() == "nav" && has_class(child, "mu-subview-nav") {
            subview_nav_html = Some(orig_slice(html, &map, child).to_owned());
        } else if child.tag_name().name() == "main" && has_class(child, "mu-scene-main") {
            main_node = Some(child);
        } else if child.tag_name().name() == "footer" && has_class(child, "mu-scene-footer") {
            footer_html = Some(orig_slice(html, &map, child).to_owned());
        }
    }

    let main = main_node?;
    let main_outer_html = orig_slice(html, &map, main).to_owned();
    let mut banners = Vec::new();
    let mut grid_outer_html = None;
    let mut sections = Vec::new();

    for child in main.children().filter(Node::is_element) {
        if has_class(child, "mu-banner") {
            let bid = child.attribute("data-banner-id")?.to_owned();
            banners.push((bid, orig_slice(html, &map, child).to_owned()));
        } else if has_class(child, "mu-scene-grid") {
            grid_outer_html = Some(orig_slice(html, &map, child).to_owned());
            for sec in child.children().filter(Node::is_element) {
                if sec.tag_name().name() == "section" && has_class(sec, "mu-section") {
                    sections.push(parse_section(html, &map, sec)?);
                }
            }
        }
    }

    Some(ParsedScene {
        area,
        subview,
        viewport,
        header: header?,
        subview_nav_html,
        banners,
        main_outer_html,
        grid_outer_html,
        sections,
        footer_html,
        dialog,
    })
}

fn diff_header(prev: &ParsedHeader, next: &ParsedHeader, ops: &mut Vec<DomPatchOp>) {
    if norm_eq(&prev.outer_html, &next.outer_html) {
        return;
    }
    let same_structure = prev.open_tag == next.open_tag
        && prev.brand_html.is_some() == next.brand_html.is_some()
        && prev.area_nav_html.is_some() == next.area_nav_html.is_some()
        && prev.selector_slot.as_ref().map(|(s, _)| *s)
            == next.selector_slot.as_ref().map(|(s, _)| *s)
        && prev.status_lamps_html.is_some() == next.status_lamps_html.is_some()
        && prev.header_actions_html.is_some() == next.header_actions_html.is_some();

    if !same_structure {
        ops.push(DomPatchOp::ReplaceOuterHtml {
            selector: "header.mu-scene-header".to_owned(),
            html: next.outer_html.clone(),
        });
        return;
    }

    for (sel, p_slot, n_slot) in [
        (".mu-scene-brand", &prev.brand_html, &next.brand_html),
        ("nav.mu-area-nav", &prev.area_nav_html, &next.area_nav_html),
        (
            ".mu-status-lamps",
            &prev.status_lamps_html,
            &next.status_lamps_html,
        ),
        (
            ".mu-header-actions",
            &prev.header_actions_html,
            &next.header_actions_html,
        ),
    ] {
        if let (Some(a), Some(b)) = (p_slot, n_slot) {
            if !norm_eq(a, b) {
                ops.push(DomPatchOp::ReplaceOuterHtml {
                    selector: sel.to_owned(),
                    html: b.clone(),
                });
            }
        }
    }

    if let (Some((sel, a)), Some((_, b))) = (&prev.selector_slot, &next.selector_slot) {
        if !norm_eq(a, b) {
            ops.push(DomPatchOp::ReplaceOuterHtml {
                selector: (*sel).to_owned(),
                html: b.clone(),
            });
        }
    }
}

fn is_ordered_subsequence(smaller: &[&str], larger: &[&str]) -> bool {
    let mut j = 0_usize;
    for &item in smaller {
        while j < larger.len() && larger[j] != item {
            j += 1;
        }
        if j == larger.len() {
            return false;
        }
        j += 1;
    }
    true
}

fn diff_section(prev: &ParsedSection, next: &ParsedSection, ops: &mut Vec<DomPatchOp>) {
    if norm_eq(&prev.outer_html, &next.outer_html) {
        return;
    }
    let sec_sel = format!(
        r#"section.mu-section[data-section-id="{}"]"#,
        escape_css_attr(&next.id)
    );
    if prev.open_tag != next.open_tag {
        ops.push(DomPatchOp::ReplaceOuterHtml {
            selector: sec_sel,
            html: next.outer_html.clone(),
        });
        return;
    }

    let prev_comp_ids: Vec<&str> = prev.components.iter().map(|(id, _)| id.as_str()).collect();
    let next_comp_ids: Vec<&str> = next.components.iter().map(|(id, _)| id.as_str()).collect();
    let unique_ids = has_unique_ids(&prev_comp_ids) && has_unique_ids(&next_comp_ids);

    // If head or pagination presence toggled, replace the section inner HTML cleanly.
    if prev.head_html.is_some() != next.head_html.is_some()
        || prev.pagination_html.is_some() != next.pagination_html.is_some()
    {
        ops.push(DomPatchOp::ReplaceInnerHtml {
            selector: sec_sel,
            html: next.inner_html.clone(),
        });
        return;
    }

    // If sparkline grid membership changed in a mixed section, replace section inner HTML.
    if (prev.has_mixed_sparklines || next.has_mixed_sparklines)
        && (prev_comp_ids != next_comp_ids
            || prev.sparkline_grid_ids != next.sparkline_grid_ids
            || !unique_ids)
    {
        ops.push(DomPatchOp::ReplaceInnerHtml {
            selector: sec_sel,
            html: next.inner_html.clone(),
        });
        return;
    }

    // Pure sparkline-grid section where cards were added/removed/reordered.
    let both_pure_sparkline = !prev.has_mixed_sparklines
        && !next.has_mixed_sparklines
        && prev.sparkline_grid_inner_html.is_some()
        && next.sparkline_grid_inner_html.is_some()
        && prev.sparkline_grid_ids.len() == prev.components.len()
        && next.sparkline_grid_ids.len() == next.components.len();

    if prev_comp_ids != next_comp_ids || !unique_ids {
        if both_pure_sparkline {
            if let (Some(a), Some(b)) = (&prev.head_html, &next.head_html) {
                if !norm_eq(a, b) {
                    ops.push(DomPatchOp::ReplaceOuterHtml {
                        selector: format!("{sec_sel} > header.mu-section-header"),
                        html: b.clone(),
                    });
                }
            }
            if let Some(grid_inner) = &next.sparkline_grid_inner_html {
                ops.push(DomPatchOp::ReplaceInnerHtml {
                    selector: format!("{sec_sel} > .mu-sparkline-grid"),
                    html: grid_inner.clone(),
                });
            }
            if let (Some(a), Some(b)) = (&prev.pagination_html, &next.pagination_html) {
                if !norm_eq(a, b) {
                    ops.push(DomPatchOp::ReplaceOuterHtml {
                        selector: format!("{sec_sel} > nav.mu-pagination"),
                        html: b.clone(),
                    });
                }
            }
        } else {
            ops.push(DomPatchOp::ReplaceInnerHtml {
                selector: sec_sel,
                html: next.inner_html.clone(),
            });
        }
        return;
    }

    // Structural match: patch only the changed header, individual component(s), and pagination.
    if let (Some(a), Some(b)) = (&prev.head_html, &next.head_html) {
        if !norm_eq(a, b) {
            ops.push(DomPatchOp::ReplaceOuterHtml {
                selector: format!("{sec_sel} > header.mu-section-header"),
                html: b.clone(),
            });
        }
    }
    for ((cid, p_html), (_, n_html)) in prev.components.iter().zip(next.components.iter()) {
        if !norm_eq(p_html, n_html) {
            ops.push(DomPatchOp::ReplaceOuterHtml {
                selector: format!(
                    r#"{sec_sel} [data-component-id="{}"]"#,
                    escape_css_attr(cid)
                ),
                html: n_html.clone(),
            });
        }
    }
    if let (Some(a), Some(b)) = (&prev.pagination_html, &next.pagination_html) {
        if !norm_eq(a, b) {
            ops.push(DomPatchOp::ReplaceOuterHtml {
                selector: format!("{sec_sel} > nav.mu-pagination"),
                html: b.clone(),
            });
        }
    }
}

/// Compute a surgical DOM patch plan between two consecutive `HtmlCoreSkin` scene renders.
///
/// Falls back to [`ScenePatchPlan::ReplaceDashboard`] when parsing fails, when
/// `.mu-console-scene` is absent (e.g. `ConsoleSkin::Wireframe` SVG), or when
/// `data-area`, `data-subview`, or `data-viewport` changed.
#[must_use]
pub fn diff_html_scenes(prev_html: &str, next_html: &str) -> ScenePatchPlan {
    if norm_eq(prev_html, next_html) {
        return ScenePatchPlan::NoOp;
    }
    let (Some(prev), Some(next)) = (parse_scene(prev_html), parse_scene(next_html)) else {
        return ScenePatchPlan::ReplaceDashboard;
    };
    if prev.area != next.area || prev.subview != next.subview || prev.viewport != next.viewport {
        return ScenePatchPlan::ReplaceDashboard;
    }

    let mut ops = Vec::new();
    diff_header(&prev.header, &next.header, &mut ops);

    match (&prev.subview_nav_html, &next.subview_nav_html) {
        (Some(a), Some(b)) => {
            if !norm_eq(a, b) {
                ops.push(DomPatchOp::ReplaceOuterHtml {
                    selector: "nav.mu-subview-nav".to_owned(),
                    html: b.clone(),
                });
            }
        }
        (Some(_), None) => ops.push(DomPatchOp::Remove {
            selector: "nav.mu-subview-nav".to_owned(),
        }),
        (None, Some(_)) => return ScenePatchPlan::ReplaceDashboard,
        (None, None) => {}
    }

    let mut main_replaced = false;
    let prev_banner_ids: Vec<&str> = prev.banners.iter().map(|(id, _)| id.as_str()).collect();
    let next_banner_ids: Vec<&str> = next.banners.iter().map(|(id, _)| id.as_str()).collect();
    let banners_unique = has_unique_ids(&prev_banner_ids) && has_unique_ids(&next_banner_ids);

    if banners_unique && prev_banner_ids == next_banner_ids {
        for ((bid, p_html), (_, n_html)) in prev.banners.iter().zip(next.banners.iter()) {
            if !norm_eq(p_html, n_html) {
                ops.push(DomPatchOp::ReplaceOuterHtml {
                    selector: format!(r#".mu-banner[data-banner-id="{}"]"#, escape_css_attr(bid)),
                    html: n_html.clone(),
                });
            }
        }
    } else if banners_unique && is_ordered_subsequence(&next_banner_ids, &prev_banner_ids) {
        for (bid, _) in &prev.banners {
            if !next_banner_ids.contains(&bid.as_str()) {
                ops.push(DomPatchOp::Remove {
                    selector: format!(r#".mu-banner[data-banner-id="{}"]"#, escape_css_attr(bid)),
                });
            }
        }
        for (bid, n_html) in &next.banners {
            if let Some((_, p_html)) = prev.banners.iter().find(|(id, _)| id == bid) {
                if !norm_eq(p_html, n_html) {
                    ops.push(DomPatchOp::ReplaceOuterHtml {
                        selector: format!(
                            r#".mu-banner[data-banner-id="{}"]"#,
                            escape_css_attr(bid)
                        ),
                        html: n_html.clone(),
                    });
                }
            }
        }
    } else {
        ops.push(DomPatchOp::ReplaceOuterHtml {
            selector: "main.mu-scene-main".to_owned(),
            html: next.main_outer_html.clone(),
        });
        main_replaced = true;
    }

    if !main_replaced {
        let prev_sec_ids: Vec<&str> = prev.sections.iter().map(|s| s.id.as_str()).collect();
        let next_sec_ids: Vec<&str> = next.sections.iter().map(|s| s.id.as_str()).collect();
        if prev_sec_ids == next_sec_ids && has_unique_ids(&next_sec_ids) {
            for (p_sec, n_sec) in prev.sections.iter().zip(next.sections.iter()) {
                diff_section(p_sec, n_sec, &mut ops);
            }
        } else if let (Some(_), Some(next_grid)) = (&prev.grid_outer_html, &next.grid_outer_html) {
            ops.push(DomPatchOp::ReplaceOuterHtml {
                selector: ".mu-scene-grid".to_owned(),
                html: next_grid.clone(),
            });
        } else {
            ops.push(DomPatchOp::ReplaceOuterHtml {
                selector: "main.mu-scene-main".to_owned(),
                html: next.main_outer_html.clone(),
            });
        }
    }

    match (&prev.footer_html, &next.footer_html) {
        (Some(a), Some(b)) => {
            if !norm_eq(a, b) {
                ops.push(DomPatchOp::ReplaceOuterHtml {
                    selector: "footer.mu-scene-footer".to_owned(),
                    html: b.clone(),
                });
            }
        }
        (Some(_), None) => ops.push(DomPatchOp::Remove {
            selector: "footer.mu-scene-footer".to_owned(),
        }),
        (None, Some(b)) => ops.push(DomPatchOp::InsertAdjacentHtmlEnd {
            selector: ".mu-console-scene".to_owned(),
            html: b.clone(),
        }),
        (None, None) => {}
    }

    match (&prev.dialog, &next.dialog) {
        (Some((pa, pb)), Some((na, nb))) if pa == na => {
            if !norm_eq(pb, nb) {
                ops.push(DomPatchOp::ReplaceOuterHtml {
                    selector: format!(r#"dialog[id="{}"]"#, escape_css_attr(na)),
                    html: nb.clone(),
                });
            }
        }
        (Some((pa, _)), Some((_, nb))) => {
            ops.push(DomPatchOp::Remove {
                selector: format!(r#"dialog[id="{}"]"#, escape_css_attr(pa)),
            });
            ops.push(DomPatchOp::InsertAdjacentHtmlEnd {
                selector: "#muconsole-dashboard".to_owned(),
                html: nb.clone(),
            });
        }
        (Some((pa, _)), None) => ops.push(DomPatchOp::Remove {
            selector: format!(r#"dialog[id="{}"]"#, escape_css_attr(pa)),
        }),
        (None, Some((_, nb))) => ops.push(DomPatchOp::InsertAdjacentHtmlEnd {
            selector: "#muconsole-dashboard".to_owned(),
            html: nb.clone(),
        }),
        (None, None) => {}
    }

    if ops.is_empty() {
        ScenePatchPlan::NoOp
    } else {
        ScenePatchPlan::Patch(ops)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::render_console_with_skin;
    use crate::state::ConsoleState;
    use mu_console_layout::Viewport;
    use mu_console_protocol::{
        encode, AuthState, AuthStatus, ConsoleSkin, DataEvent, RiskConfirmAction,
        RiskConfirmDialogModel, ViewModel,
    };

    fn base_scene(
        banners: &str,
        sec_a_body: &str,
        sec_b_body: &str,
        footer: &str,
        dialog: &str,
    ) -> String {
        format!(
            r#"<div class="mu-console-scene" data-skin="html" data-area="ci" data-subview="scorecards" data-viewport="wide"><header class="mu-scene-header" role="banner"><div class="mu-scene-brand"><span class="mu-scene-title">MuConsole</span><span class="mu-area-pill" data-active-area="ci">CI</span></div><div class="mu-status-lamps" role="status"><span class="mu-lamp" data-tone="pass">OK</span></div></header><nav class="mu-subview-nav" aria-label="Sub-views"><div class="mu-segmented"><button type="button" class="mu-tab" data-active="true">Scorecards</button></div></nav><main class="mu-scene-main" id="muconsole-main" tabindex="-1">{banners}<div class="mu-scene-grid"><section class="mu-section" data-section-id="sec-a" data-tone="neutral" aria-label="Alpha"><header class="mu-section-header"><h2>Alpha</h2></header>{sec_a_body}</section><section class="mu-section" data-section-id="sec-b" data-tone="neutral" aria-label="Beta"><header class="mu-section-header"><h2>Beta</h2></header>{sec_b_body}</section></div></main>{footer}</div>{dialog}"#
        )
    }

    #[test]
    fn deferral_guard_respects_pointer_and_selection() {
        assert!(!should_defer_background_repaint(false, false));
        assert!(should_defer_background_repaint(true, false));
        assert!(should_defer_background_repaint(false, true));
        assert!(should_defer_background_repaint(true, true));
    }

    #[test]
    fn identical_scenes_are_noop() {
        let html = base_scene(
            "",
            r#"<div class="mu-card mu-table-wrap" data-component-id="tbl-1"><table class="mu-table"><tr><td>ok</td></tr></table></div>"#,
            r#"<div class="mu-card mu-kv-list" data-component-id="kv-1"><dl></dl></div>"#,
            r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#,
            "",
        );
        assert_eq!(diff_html_scenes(&html, &html), ScenePatchPlan::NoOp);
    }

    #[test]
    fn single_sparkline_or_table_update_patches_only_that_component() {
        let prev = base_scene(
            "",
            r#"<div class="mu-sparkline-grid"><article class="mu-card mu-sparkline-card" data-component-id="spk-0"><strong>95%</strong></article><article class="mu-card mu-sparkline-card" data-component-id="spk-1"><strong>88%</strong></article></div>"#,
            r#"<div class="mu-card mu-table-wrap" data-component-id="tbl-runs"><table class="mu-table"><tr><td>#41</td></tr></table></div>"#,
            r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#,
            "",
        );
        let next_spk = base_scene(
            "",
            r#"<div class="mu-sparkline-grid"><article class="mu-card mu-sparkline-card" data-component-id="spk-0"><strong>99%</strong></article><article class="mu-card mu-sparkline-card" data-component-id="spk-1"><strong>88%</strong></article></div>"#,
            r#"<div class="mu-card mu-table-wrap" data-component-id="tbl-runs"><table class="mu-table"><tr><td>#41</td></tr></table></div>"#,
            r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#,
            "",
        );
        assert_eq!(
            diff_html_scenes(&prev, &next_spk),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceOuterHtml {
                selector: r#"section.mu-section[data-section-id="sec-a"] [data-component-id="spk-0"]"#.to_owned(),
                html: r#"<article class="mu-card mu-sparkline-card" data-component-id="spk-0"><strong>99%</strong></article>"#.to_owned(),
            }])
        );

        let next_tbl = base_scene(
            "",
            r#"<div class="mu-sparkline-grid"><article class="mu-card mu-sparkline-card" data-component-id="spk-0"><strong>95%</strong></article><article class="mu-card mu-sparkline-card" data-component-id="spk-1"><strong>88%</strong></article></div>"#,
            r#"<div class="mu-card mu-table-wrap" data-component-id="tbl-runs"><table class="mu-table"><tr><td>#42</td></tr></table></div>"#,
            r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#,
            "",
        );
        assert_eq!(
            diff_html_scenes(&prev, &next_tbl),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceOuterHtml {
                selector: r#"section.mu-section[data-section-id="sec-b"] [data-component-id="tbl-runs"]"#.to_owned(),
                html: r#"<div class="mu-card mu-table-wrap" data-component-id="tbl-runs"><table class="mu-table"><tr><td>#42</td></tr></table></div>"#.to_owned(),
            }])
        );
    }

    #[test]
    fn component_add_remove_replaces_only_target_section_container() {
        let prev_spk = base_scene(
            "",
            r#"<div class="mu-sparkline-grid"><article class="mu-card" data-component-id="spk-0">A</article></div>"#,
            r#"<div class="mu-card" data-component-id="tbl-1">T</div>"#,
            "",
            "",
        );
        let next_spk = base_scene(
            "",
            r#"<div class="mu-sparkline-grid"><article class="mu-card" data-component-id="spk-0">A</article><article class="mu-card" data-component-id="spk-1">B</article></div>"#,
            r#"<div class="mu-card" data-component-id="tbl-1">T</div>"#,
            "",
            "",
        );
        assert_eq!(
            diff_html_scenes(&prev_spk, &next_spk),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceInnerHtml {
                selector: r#"section.mu-section[data-section-id="sec-a"] > .mu-sparkline-grid"#.to_owned(),
                html: r#"<article class="mu-card" data-component-id="spk-0">A</article><article class="mu-card" data-component-id="spk-1">B</article>"#.to_owned(),
            }])
        );

        let next_tbl = base_scene(
            "",
            r#"<div class="mu-sparkline-grid"><article class="mu-card" data-component-id="spk-0">A</article></div>"#,
            r#"<div class="mu-card" data-component-id="tbl-1">T</div><div class="mu-card" data-component-id="kv-2">K</div>"#,
            "",
            "",
        );
        assert_eq!(
            diff_html_scenes(&prev_spk, &next_tbl),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceInnerHtml {
                selector: r#"section.mu-section[data-section-id="sec-b"]"#.to_owned(),
                html: r#"<header class="mu-section-header"><h2>Beta</h2></header><div class="mu-card" data-component-id="tbl-1">T</div><div class="mu-card" data-component-id="kv-2">K</div>"#.to_owned(),
            }])
        );
    }

    #[test]
    fn banner_appear_update_and_remove() {
        let no_banner = base_scene(
            "",
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            "",
        );
        let b1 = r#"<div class="mu-banner" role="alert" data-banner-id="banner-a" data-tone="warn"><p>Warn 1</p></div>"#;
        let b1_updated = r#"<div class="mu-banner" role="alert" data-banner-id="banner-a" data-tone="fail"><p>Fail 1</p></div>"#;
        let with_b1 = base_scene(
            b1,
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            "",
        );
        let with_b1_updated = base_scene(
            b1_updated,
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            "",
        );

        let appear = diff_html_scenes(&no_banner, &with_b1);
        assert!(matches!(
            appear,
            ScenePatchPlan::Patch(ref ops)
                if ops.len() == 1
                    && matches!(&ops[0], DomPatchOp::ReplaceOuterHtml { selector, .. } if selector == "main.mu-scene-main")
        ));
        assert!(plan_touches_obs_logs(&appear));

        assert_eq!(
            diff_html_scenes(&with_b1, &with_b1_updated),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceOuterHtml {
                selector: r#".mu-banner[data-banner-id="banner-a"]"#.to_owned(),
                html: b1_updated.to_owned(),
            }])
        );

        assert_eq!(
            diff_html_scenes(&with_b1, &no_banner),
            ScenePatchPlan::Patch(vec![DomPatchOp::Remove {
                selector: r#".mu-banner[data-banner-id="banner-a"]"#.to_owned(),
            }])
        );
    }

    #[test]
    fn dialog_open_update_swap_and_close_preserve_html5_void_and_boolean_attrs() {
        let closed = base_scene(
            "",
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            "",
        );
        let dlg1 = r#"<dialog open class="mu-dialog" id="dlg-confirm"><input type="text" value="a"><button type="button" disabled>Confirm</button></dialog>"#;
        let dlg1_upd = r#"<dialog open class="mu-dialog" id="dlg-confirm"><input type="text" value="RESTART"><button type="button">Confirm</button></dialog>"#;
        let dlg2 = r#"<dialog open class="mu-dialog" id="dlg-roles"><p>Roles</p></dialog>"#;
        let open1 = base_scene(
            "",
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            dlg1,
        );
        let open1_upd = base_scene(
            "",
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            dlg1_upd,
        );
        let open2 = base_scene(
            "",
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            dlg2,
        );

        assert_eq!(
            diff_html_scenes(&closed, &open1),
            ScenePatchPlan::Patch(vec![DomPatchOp::InsertAdjacentHtmlEnd {
                selector: "#muconsole-dashboard".to_owned(),
                html: dlg1.to_owned(),
            }])
        );
        assert_eq!(
            diff_html_scenes(&open1, &open1_upd),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceOuterHtml {
                selector: r#"dialog[id="dlg-confirm"]"#.to_owned(),
                html: dlg1_upd.to_owned(),
            }])
        );
        assert_eq!(
            diff_html_scenes(&open1, &open2),
            ScenePatchPlan::Patch(vec![
                DomPatchOp::Remove {
                    selector: r#"dialog[id="dlg-confirm"]"#.to_owned(),
                },
                DomPatchOp::InsertAdjacentHtmlEnd {
                    selector: "#muconsole-dashboard".to_owned(),
                    html: dlg2.to_owned(),
                },
            ])
        );
        assert_eq!(
            diff_html_scenes(&open1, &closed),
            ScenePatchPlan::Patch(vec![DomPatchOp::Remove {
                selector: r#"dialog[id="dlg-confirm"]"#.to_owned(),
            }])
        );
    }

    #[test]
    fn lease_timer_only_diff_is_noop() {
        let prev = base_scene(
            r#"<div class="mu-banner" data-banner-id="banner-role-renew-admin"><p>expires in <span class="mu-lease-timer" data-lease-timer="renew-rem:admin">04:59</span> (idle <span class="mu-lease-timer" data-lease-timer="renew-idle:admin">01:30</span>)</p></div>"#,
            r#"<div class="mu-card" data-component-id="kv-1"><button type="button" data-action="hdr-role" aria-label="ops +admin[04:59]">+admin</button></div>"#,
            "",
            "",
            "",
        );
        let next = base_scene(
            r#"<div class="mu-banner" data-banner-id="banner-role-renew-admin"><p>expires in <span class="mu-lease-timer" data-lease-timer="renew-rem:admin">04:58</span> (idle <span class="mu-lease-timer" data-lease-timer="renew-idle:admin">01:29</span>)</p></div>"#,
            r#"<div class="mu-card" data-component-id="kv-1"><button type="button" data-action="hdr-role" aria-label="ops +admin[04:58]">+admin</button></div>"#,
            "",
            "",
            "",
        );
        assert_eq!(diff_html_scenes(&prev, &next), ScenePatchPlan::NoOp);
    }

    #[test]
    fn area_subview_viewport_wireframe_and_malformed_fallback() {
        let a = base_scene("", "", "", "", "");
        let diff_area = a.replace(r#"data-area="ci""#, r#"data-area="delivery""#);
        let diff_subview = a.replace(r#"data-subview="scorecards""#, r#"data-subview="logs""#);
        let diff_vp = a.replace(r#"data-viewport="wide""#, r#"data-viewport="phone""#);
        assert_eq!(
            diff_html_scenes(&a, &diff_area),
            ScenePatchPlan::ReplaceDashboard
        );
        assert_eq!(
            diff_html_scenes(&a, &diff_subview),
            ScenePatchPlan::ReplaceDashboard
        );
        assert_eq!(
            diff_html_scenes(&a, &diff_vp),
            ScenePatchPlan::ReplaceDashboard
        );

        let svg_a = r#"<svg viewBox="0 0 100 100"><text>A</text></svg>"#;
        let svg_b = r#"<svg viewBox="0 0 100 100"><text>B</text></svg>"#;
        assert_eq!(
            diff_html_scenes(svg_a, svg_b),
            ScenePatchPlan::ReplaceDashboard
        );
        assert_eq!(
            diff_html_scenes(&a, r#"<div class="mu-console-scene"><broken>"#),
            ScenePatchPlan::ReplaceDashboard
        );
    }

    #[test]
    fn header_slot_footer_and_obs_anchor_predicates() {
        let prev = base_scene(
            "",
            r#"<div class="mu-log-viewer" data-component-id="obs-logs-viewer"><ol class="mu-log-lines"></ol></div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#,
            "",
        );
        let lamps_upd = prev.replace(
            r#"<span class="mu-lamp" data-tone="pass">OK</span>"#,
            r#"<span class="mu-lamp" data-tone="warn">DEGRADED</span>"#,
        );
        let plan_lamps = diff_html_scenes(&prev, &lamps_upd);
        assert_eq!(
            plan_lamps,
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceOuterHtml {
                selector: ".mu-status-lamps".to_owned(),
                html: r#"<div class="mu-status-lamps" role="status"><span class="mu-lamp" data-tone="warn">DEGRADED</span></div>"#.to_owned(),
            }])
        );
        assert!(!plan_touches_obs_logs(&plan_lamps));

        let obs_upd = prev.replace(
            r#"<ol class="mu-log-lines"></ol>"#,
            r#"<ol class="mu-log-lines"><li data-log-key="1:a">line</li></ol>"#,
        );
        let plan_obs = diff_html_scenes(&prev, &obs_upd);
        assert!(plan_touches_obs_logs(&plan_obs));

        let footer_rm = prev.replace(
            r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#,
            "",
        );
        assert_eq!(
            diff_html_scenes(&prev, &footer_rm),
            ScenePatchPlan::Patch(vec![DomPatchOp::Remove {
                selector: "footer.mu-scene-footer".to_owned(),
            }])
        );
        assert_eq!(
            diff_html_scenes(&footer_rm, &prev),
            ScenePatchPlan::Patch(vec![DomPatchOp::InsertAdjacentHtmlEnd {
                selector: ".mu-console-scene".to_owned(),
                html: r#"<footer class="mu-scene-footer" role="contentinfo">Connected</footer>"#
                    .to_owned(),
            }])
        );
    }

    #[test]
    fn section_header_and_section_list_changes_patch_expected_containers() {
        let prev = base_scene(
            "",
            r#"<div class="mu-card" data-component-id="kv-1">1</div>"#,
            r#"<div class="mu-card" data-component-id="kv-2">2</div>"#,
            "",
            "",
        );
        let head_upd = prev.replace(
            r#"<header class="mu-section-header"><h2>Alpha</h2></header>"#,
            r#"<header class="mu-section-header"><h2>Alpha (Live)</h2></header>"#,
        );
        assert_eq!(
            diff_html_scenes(&prev, &head_upd),
            ScenePatchPlan::Patch(vec![DomPatchOp::ReplaceOuterHtml {
                selector:
                    r#"section.mu-section[data-section-id="sec-a"] > header.mu-section-header"#
                        .to_owned(),
                html: r#"<header class="mu-section-header"><h2>Alpha (Live)</h2></header>"#
                    .to_owned(),
            }])
        );

        let sec_added = prev.replace(
            r#"</div></main>"#,
            r#"<section class="mu-section" data-section-id="sec-c" data-tone="neutral" aria-label="Gamma"><header class="mu-section-header"><h2>Gamma</h2></header></section></div></main>"#,
        );
        let sec_plan = diff_html_scenes(&prev, &sec_added);
        assert!(matches!(
            sec_plan,
            ScenePatchPlan::Patch(ref ops)
                if ops.len() == 1
                    && matches!(&ops[0], DomPatchOp::ReplaceOuterHtml { selector, .. } if selector == ".mu-scene-grid")
        ));
        assert!(plan_touches_obs_logs(&sec_plan));
    }

    #[test]
    fn real_rendered_html_core_skin_scene_and_risk_dialog_diff_cleanly() {
        let mut st = ConsoleState::new();
        let vm = ViewModel {
            auth: AuthState {
                status: AuthStatus::Active,
                github_login: Some("ops".into()),
                passkey_count: 1,
                active_policies: vec!["system:dashboard.read".into(), "ci:queue.read".into()],
                ..AuthState::default()
            },
            ..ViewModel::default()
        };
        st.on_worker_frame(&encode(&DataEvent::Snapshot(vm)).expect("encode"));
        let vp = Viewport::new(1440.0, 900.0);
        let html_no_dlg = render_console_with_skin(ConsoleSkin::Html, &st, vp);

        st.local_dialog = Some(mu_console_protocol::DialogModel::RiskConfirm(
            RiskConfirmDialogModel {
                action: RiskConfirmAction::RestartCiJob {
                    job_id: 42,
                    job_id_str: "job-42".into(),
                    repo: mu_console_protocol::RepoId::new("LMA1980", "mu-console-ui"),
                },
                confirmation_phrase: Some("RESTART job-42".into()),
                typed_confirmation: String::new(),
            },
        ));
        let html_with_dlg = render_console_with_skin(ConsoleSkin::Html, &st, vp);
        let plan = diff_html_scenes(&html_no_dlg, &html_with_dlg);
        assert!(
            matches!(
                plan,
                ScenePatchPlan::Patch(ref ops)
                    if ops.len() == 1
                        && matches!(
                            &ops[0],
                            DomPatchOp::InsertAdjacentHtmlEnd { selector, html }
                                if selector == "#muconsole-dashboard" && html.starts_with("<dialog ")
                        )
            ),
            "unexpected plan: {plan:?}"
        );

        let html_with_dlg_2 = {
            st.set_risk_confirm_input("RESTART");
            render_console_with_skin(ConsoleSkin::Html, &st, vp)
        };
        let plan_upd = diff_html_scenes(&html_with_dlg, &html_with_dlg_2);
        assert!(
            matches!(
                plan_upd,
                ScenePatchPlan::Patch(ref ops)
                    if ops.len() == 1
                        && matches!(&ops[0], DomPatchOp::ReplaceOuterHtml { selector, .. } if selector.starts_with("dialog[id="))
            ),
            "unexpected update plan: {plan_upd:?}"
        );
    }
}
