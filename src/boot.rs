// SPDX-License-Identifier: AGPL-3.0-only
//! Main-thread bootstrap (`wasm32` only): spawn the data worker, forward
//! configuration and visibility, bind DOM click/key/input/pointer/hash/wheel
//! events across all 8 Areas and 27 Sub-Views, handle WebAuthn Passkey
//! registration & `Timed` role elevation ceremonies, and synchronize browser
//! storage and hash routes across both [`HtmlCoreSkin`] and [`WireframeSkin`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use js_sys::{Array, ArrayBuffer, Date, Function, Object, Promise, Reflect, Uint8Array, JSON};
use mu_console_layout::{SafeArea, Viewport};
use mu_console_protocol::{dto::paths, AuthStatus, ConsoleSkin, UiCommand, WorkerConfig};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{
    console, Element, Event, HtmlElement, HtmlInputElement, KeyboardEvent, MessageEvent,
    MouseEvent, WheelEvent, Worker,
};

use crate::client::{reload_banner_text, ClientUpdate, DataClient, WORKER_URL};
use crate::components::{
    filter_placeholder_for_state, render_console, render_html_shell, strip_lease_timer_values,
};
use crate::copy;
use crate::dom_patch::{
    diff_html_scenes, plan_touches_obs_logs, should_defer_background_repaint, DomPatchOp,
    ScenePatchPlan,
};
use crate::roles::resolve_lease_timer_text;
use crate::router::{format_hash, has_explicit_route};
use crate::state::{
    extract_invite_token, font_slug, is_action_root_boundary, is_passive_container_control_id,
    skin_slug, ConsoleState, StoredRepoSync, WebAuthnRequest, ACTION_ATTRS, FONT_STORAGE_KEY,
    PENDING_HASH_STORAGE_KEY, PENDING_INVITE_STORAGE_KEY, REPO_STORAGE_KEY, SKIN_STORAGE_KEY,
};
use crate::webauthn::{
    b64url_decode, b64url_encode, elevate_start_body, extract_webauthn_http_error,
    format_webauthn_js_error, passkey_manage_start_body, register_start_body, renew_start_body,
    wrap_credential_envelope_json,
};

thread_local! {
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
    static LAST_RENDER: RefCell<String> = const { RefCell::new(String::new()) };
    static LAST_RENDER_RAW: RefCell<String> = const { RefCell::new(String::new()) };
    static LAST_HEADER_ROLES_KEY: RefCell<String> = const { RefCell::new(String::new()) };
    static LAST_SHELL_AUTH: RefCell<Option<(AuthStatus, bool, bool)>> = const { RefCell::new(None) };
    static POINTER_DOWN_AT_MS: RefCell<Option<u64>> = const { RefCell::new(None) };
    static DEFERRED_REPAINT: Cell<bool> = const { Cell::new(false) };
    static LAST_OBS_SCROLL_TRIGGER: Cell<(u64, u32, usize, i8)> = const { Cell::new((0, 0, 0, 0)) };
    static DEBOUNCE_TIMER_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

fn schedule_debounce_if_needed(state: &Rc<RefCell<ConsoleState>>, worker: &Worker) {
    let needs_tick = {
        let st = state.borrow();
        st.pending_select_at_ms.is_some() || st.pending_filter_at_ms.is_some()
    };
    if !needs_tick || DEBOUNCE_TIMER_ACTIVE.with(|d| d.replace(true)) {
        return;
    }
    let Some(win) = web_sys::window() else {
        DEBOUNCE_TIMER_ACTIVE.with(|d| d.set(false));
        return;
    };
    let state_cb = Rc::clone(state);
    let worker_cb = worker.clone();
    let cb = Closure::once(move || {
        DEBOUNCE_TIMER_ACTIVE.with(|d| d.set(false));
        let cmds = {
            let mut st = state_cb.borrow_mut();
            let c = st.tick(now_ms());
            if !c.is_empty() {
                sync_browser_state(&mut st);
            }
            c
        };
        if !cmds.is_empty() {
            send_all(&worker_cb, &cmds);
            let st = state_cb.borrow();
            repaint(&st);
        }
        schedule_debounce_if_needed(&state_cb, &worker_cb);
    });
    let _ =
        win.set_timeout_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), 50);
    cb.forget();
}

fn has_active_text_selection(win: &web_sys::Window) -> bool {
    win.get_selection()
        .ok()
        .flatten()
        .is_some_and(|sel| sel.range_count() > 0 && !sel.is_collapsed())
}

fn should_defer_repaint() -> bool {
    let has_selection = web_sys::window().is_some_and(|w| has_active_text_selection(&w));
    should_defer_background_repaint(is_pointer_press_active(), has_selection)
}

fn now_ms() -> u64 {
    Date::now() as u64
}

fn is_pointer_press_active() -> bool {
    POINTER_DOWN_AT_MS.with(|slot| {
        let Some(down_at) = *slot.borrow() else {
            return false;
        };
        if now_ms().saturating_sub(down_at) < 500 {
            true
        } else {
            *slot.borrow_mut() = None;
            false
        }
    })
}

fn query_selector_all(doc: &web_sys::Document, selector: &str) -> Option<Array> {
    let qsa_fn = Reflect::get(doc.as_ref(), &JsValue::from_str("querySelectorAll"))
        .ok()
        .and_then(|v| v.dyn_into::<Function>().ok())?;
    let node_list = qsa_fn
        .call1(doc.as_ref(), &JsValue::from_str(selector))
        .ok()?;
    Some(Array::from(&node_list))
}

/// Post a command as a transferred `ArrayBuffer`.
fn send(worker: &Worker, cmd: &UiCommand) {
    if let Ok(bytes) = DataClient::encode_command(cmd) {
        let buf = Uint8Array::from(bytes.as_slice()).buffer();
        let _ = worker.post_message_with_transfer(&buf, &Array::of1(&buf));
    }
}

fn send_all(worker: &Worker, cmds: &[UiCommand]) {
    for cmd in cmds {
        send(worker, cmd);
    }
}

fn sync_browser_state(st: &mut ConsoleState) {
    let Some(win) = web_sys::window() else {
        return;
    };
    if let Some(doc_el) = win.document().and_then(|d| d.document_element()) {
        let _ = doc_el.set_attribute("lang", "en");
        let _ = doc_el.set_attribute("data-skin", skin_slug(st.effective_skin()));
        let _ = doc_el.set_attribute("data-crt-font", font_slug(st.font));
    }

    let desired_hash = format_hash(&st.route);
    let current_hash = win.location().hash().unwrap_or_default();
    let replace_only = st.replace_hash_only.replace(false);
    if st.route_sync_dirty || current_hash != desired_hash {
        let updated = win
            .history()
            .ok()
            .and_then(|h| {
                if replace_only {
                    h.replace_state_with_url(&JsValue::NULL, "", Some(&desired_hash))
                } else {
                    h.push_state_with_url(&JsValue::NULL, "", Some(&desired_hash))
                }
                .ok()
            })
            .is_some();
        if !updated {
            let _ = win.location().set_hash(&desired_hash);
        }
        st.route_sync_dirty = false;
    }

    if let Ok(Some(storage)) = win.local_storage() {
        let _ = storage.set_item(FONT_STORAGE_KEY, font_slug(st.font));
        let _ = storage.set_item(SKIN_STORAGE_KEY, skin_slug(st.skin));
        let existing_repo = storage.get_item(REPO_STORAGE_KEY).ok().flatten();
        match st.stored_repo_sync(existing_repo.as_deref()) {
            StoredRepoSync::Set(repo_str) => {
                let _ = storage.set_item(REPO_STORAGE_KEY, &repo_str);
            }
            StoredRepoSync::Remove => {
                let _ = storage.remove_item(REPO_STORAGE_KEY);
            }
            StoredRepoSync::Preserve => {}
        }
    }

    if let Ok(Some(session)) = win.session_storage() {
        let auth = st.auth();
        if let Some(ref deep) = st.stashed_deep_link {
            let _ = session.set_item(PENDING_HASH_STORAGE_KEY, deep);
        } else if !matches!(
            auth.status,
            AuthStatus::Active | AuthStatus::PasskeyEnrollmentRequired
        ) && st.has_explicit_hash
            && !st.can_access_area(st.route.area)
        {
            let _ = session.set_item(PENDING_HASH_STORAGE_KEY, &desired_hash);
        } else if auth.status == AuthStatus::Active {
            let _ = session.remove_item(PENDING_HASH_STORAGE_KEY);
        }
    }
}

fn show_banner(text: &str) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let el = doc.get_element_by_id("muconsole-reload").or_else(|| {
        let el = doc.create_element("div").ok()?;
        el.set_id("muconsole-reload");
        let _ = el.set_attribute("role", "alert");
        let _ = el.set_attribute(
            "style",
            "position:fixed;inset:0 0 auto 0;padding:12px 16px;font:16px system-ui;\
             background:#ffb43a;color:#060402;z-index:10",
        );
        doc.body()?.append_child(&el).ok()?;
        Some(el)
    });
    if let Some(el) = el {
        el.set_text_content(Some(text));
    }
}

fn ensure_dyslexic_stylesheet(doc: &web_sys::Document) {
    if doc.get_element_by_id("muconsole-dyslexic-font").is_some() {
        return;
    }
    if let Ok(style) = doc.create_element("style") {
        style.set_id("muconsole-dyslexic-font");
        style.set_text_content(Some(crate::components::DYSLEXIC_FONT_FACE_CSS));
        if let Some(parent) = doc
            .query_selector("head")
            .ok()
            .flatten()
            .or_else(|| doc.body().map(Into::into))
        {
            let _ = parent.append_child(&style);
        }
    }
}

fn window_viewport(win: &web_sys::Window) -> Viewport {
    let w = win
        .inner_width()
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(1512.0);
    let h = win
        .inner_height()
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(860.0);
    Viewport::new(w, h)
}

fn auth_status_slug(status: AuthStatus) -> &'static str {
    match status {
        AuthStatus::Unresolved => "unresolved",
        AuthStatus::Anonymous => "anonymous",
        AuthStatus::AuthorizationDenied => "authorization_denied",
        AuthStatus::PasskeyEnrollmentRequired => "passkey_required",
        AuthStatus::Active => "active",
    }
}

fn capture_focus(doc: &web_sys::Document) -> Option<(String, Option<u32>)> {
    let active = doc.active_element()?;
    let id = active.id();
    if id.is_empty() {
        return None;
    }
    let caret = active
        .dyn_ref::<HtmlInputElement>()
        .and_then(|inp| inp.selection_start().ok().flatten());
    Some((id, caret))
}

fn restore_focus(doc: &web_sys::Document, saved: Option<(String, Option<u32>)>) {
    let Some((id, caret)) = saved else {
        return;
    };
    let Some(el) = doc.get_element_by_id(&id) else {
        return;
    };
    if let Ok(html) = el.clone().dyn_into::<HtmlElement>() {
        let _ = html.focus();
    }
    if let Some(pos) = caret {
        if let Ok(inp) = el.dyn_into::<HtmlInputElement>() {
            let _ = inp.set_selection_range(pos, pos);
        }
    }
}

fn repaint_lease_timers(st: &ConsoleState) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let auth = st.auth();
    if let Some(nodes) = query_selector_all(&doc, "[data-lease-timer]") {
        for idx in 0..nodes.length() {
            let Ok(el) = nodes.get(idx).dyn_into::<Element>() else {
                continue;
            };
            let Some(key) = el.get_attribute("data-lease-timer") else {
                continue;
            };
            if let Some(next_text) = resolve_lease_timer_text(&auth, &key) {
                if el.text_content().as_deref() != Some(next_text.as_str()) {
                    el.set_text_content(Some(&next_text));
                }
            }
        }
    }
    let roles_plain = st.format_header_roles();
    if let Some(roles_btn) = doc.get_element_by_id("muconsole-roles-btn") {
        if roles_btn.get_attribute("aria-label").as_deref() != Some(roles_plain.as_str()) {
            let _ = roles_btn.set_attribute("aria-label", &roles_plain);
        }
    }
    if let Some(nodes) = query_selector_all(&doc, "[data-action='hdr-role'][aria-label]") {
        for idx in 0..nodes.length() {
            let Ok(el) = nodes.get(idx).dyn_into::<Element>() else {
                continue;
            };
            if el.get_attribute("aria-label").as_deref() != Some(roles_plain.as_str()) {
                let _ = el.set_attribute("aria-label", &roles_plain);
            }
        }
    }
}

fn obs_log_lines_element(doc: &web_sys::Document) -> Option<Element> {
    doc.query_selector(".mu-log-viewer[data-component-id=\"obs-logs-viewer\"] .mu-log-lines")
        .ok()
        .flatten()
}

fn ci_log_lines_element(doc: &web_sys::Document) -> Option<Element> {
    doc.query_selector(".mu-log-viewer[data-component-id=\"ci-job-raw-logs\"] .mu-log-lines")
        .ok()
        .flatten()
}

fn capture_ci_log_scroll(doc: &web_sys::Document) -> Option<i32> {
    ci_log_lines_element(doc).map(|el| el.scroll_top())
}

fn restore_ci_log_scroll(doc: &web_sys::Document, follow: bool, prev_scroll: Option<i32>) {
    let Some(el) = ci_log_lines_element(doc) else {
        return;
    };
    if follow {
        el.set_scroll_top(el.scroll_height().max(0));
    } else if let Some(top) = prev_scroll {
        el.set_scroll_top(top.max(0));
    }
}

fn copy_invite_url_from_target(doc: &web_sys::Document, target: &Element) -> Option<String> {
    let url = target
        .closest("[data-invite-url]")
        .ok()
        .flatten()
        .and_then(|el| el.get_attribute("data-invite-url"))
        .or_else(|| {
            doc.query_selector(".mu-invite-secret")
                .ok()
                .flatten()
                .and_then(|el| el.text_content())
        })?;
    let trimmed = url.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }
    let win = web_sys::window()?;
    let nav = Reflect::get(win.as_ref(), &JsValue::from_str("navigator")).ok()?;
    let clip = Reflect::get(&nav, &JsValue::from_str("clipboard")).ok()?;
    let write_fn = Reflect::get(&clip, &JsValue::from_str("writeText")).ok()?;
    let func = write_fn.dyn_into::<Function>().ok()?;
    let _ = func.call1(&clip, &JsValue::from_str(&trimmed));
    Some(trimmed)
}

fn capture_obs_log_anchor(
    doc: &web_sys::Document,
    st: &ConsoleState,
) -> Option<(i32, Option<(String, f64)>)> {
    let el = obs_log_lines_element(doc)?;
    let prev_scroll = el.scroll_top();
    if prev_scroll <= 2
        && st
            .client
            .view()
            .is_some_and(|v| v.observe.log_window.window_start_index == 0)
    {
        return Some((0, None));
    }
    let container_top = el.get_bounding_client_rect().top();
    let mut child = el.first_element_child();
    let mut anchor = None;
    while let Some(li) = child {
        if let Some(key) = li.get_attribute("data-log-key") {
            let offset = li.get_bounding_client_rect().top() - container_top;
            if offset >= -2.0 {
                anchor = Some((key, offset));
                break;
            }
        }
        child = li.next_element_sibling();
    }
    Some((prev_scroll, anchor))
}

#[allow(clippy::cast_possible_truncation)]
fn restore_obs_log_anchor(
    doc: &web_sys::Document,
    reset: bool,
    snapshot: Option<(i32, Option<(String, f64)>)>,
) {
    let Some(el) = obs_log_lines_element(doc) else {
        return;
    };
    if reset {
        el.set_scroll_top(0);
        return;
    }
    let Some((prev_scroll, anchor)) = snapshot else {
        return;
    };
    if let Some((ref key, prev_offset)) = anchor {
        if let Ok(Some(matched)) = el.query_selector(&format!("li[data-log-key=\"{key}\"]")) {
            let container_top = el.get_bounding_client_rect().top();
            let new_offset = matched.get_bounding_client_rect().top() - container_top;
            let delta = (new_offset - prev_offset).round() as i32;
            el.set_scroll_top((el.scroll_top() + delta).max(0));
            return;
        }
    }
    el.set_scroll_top(prev_scroll.max(0));
}

fn apply_scene_patch(dash: &Element, plan: &ScenePatchPlan) -> bool {
    let ScenePatchPlan::Patch(ops) = plan else {
        return false;
    };
    for op in ops {
        match op {
            DomPatchOp::ReplaceOuterHtml { selector, html } => {
                let Ok(Some(el)) = dash.query_selector(selector) else {
                    return false;
                };
                el.set_outer_html(html);
            }
            DomPatchOp::ReplaceInnerHtml { selector, html } => {
                let Ok(Some(el)) = dash.query_selector(selector) else {
                    return false;
                };
                el.set_inner_html(html);
            }
            DomPatchOp::Remove { selector } => {
                if let Ok(Some(el)) = dash.query_selector(selector) {
                    el.remove();
                }
            }
            DomPatchOp::InsertAdjacentHtmlEnd { selector, html } => {
                let target = if selector == "#muconsole-dashboard" {
                    Some(dash.clone())
                } else {
                    dash.query_selector(selector).ok().flatten()
                };
                let Some(el) = target else {
                    return false;
                };
                if el.insert_adjacent_html("beforeend", html).is_err() {
                    return false;
                }
            }
        }
    }
    true
}

fn sync_live_region(doc: &web_sys::Document, id: &str, text: &str, sync_title: bool) {
    let Some(el) = doc.get_element_by_id(id) else {
        return;
    };
    if el.text_content().as_deref() != Some(text) {
        el.set_text_content(Some(text));
    }
    if sync_title {
        if text.is_empty() {
            if el.get_attribute("title").is_some() {
                let _ = el.remove_attribute("title");
            }
        } else if el.get_attribute("title").as_deref() != Some(text) {
            let _ = el.set_attribute("title", text);
        }
    }
}

fn repaint(st: &ConsoleState) {
    let Some(win) = web_sys::window() else {
        return;
    };
    let Some(doc) = win.document() else {
        return;
    };

    let auth = st.auth();
    let eff_skin = st.effective_skin();
    if let Some(doc_el) = doc.document_element() {
        let _ = doc_el.set_attribute("data-skin", skin_slug(eff_skin));
        let _ = doc_el.set_attribute("data-crt-font", font_slug(st.font));
    }

    let vp = window_viewport(&win);
    let rendered = render_console(st, vp, SafeArea::ZERO);
    let rendered_key = strip_lease_timer_values(&rendered);
    let shell_key = (
        auth.status,
        auth.passkey_enrollment_required,
        st.session_probe_error().is_some(),
    );
    let shell_auth_changed = LAST_SHELL_AUTH.with(|prev| {
        let mut slot = prev.borrow_mut();
        if *slot == Some(shell_key) {
            false
        } else {
            *slot = Some(shell_key);
            true
        }
    });

    let focus_snapshot = capture_focus(&doc);
    let shell_opt = doc.get_element_by_id("muconsole-shell");
    let dash_opt = doc.get_element_by_id("muconsole-dashboard");

    if let (Some(shell), Some(dash)) = (shell_opt, dash_opt) {
        let auth_slug = auth_status_slug(auth.status);
        if shell_auth_changed {
            if let Some(assertive) = doc.get_element_by_id("muconsole-aria-assertive") {
                while let Some(sib) = assertive.next_element_sibling() {
                    sib.remove();
                }
                let _ = assertive.insert_adjacent_html(
                    "afterend",
                    &crate::components::render_header_tail_html(st),
                );
            }
            let roles_key = strip_lease_timer_values(&st.format_header_roles_html());
            LAST_HEADER_ROLES_KEY.with(|last| *last.borrow_mut() = roles_key);
        }

        let (content_changed, prev_raw) = LAST_RENDER.with(|last| {
            let mut prev = last.borrow_mut();
            if *prev == rendered_key {
                (false, String::new())
            } else {
                prev.clone_from(&rendered_key);
                let old_raw = LAST_RENDER_RAW.with(|raw_slot| {
                    std::mem::replace(&mut *raw_slot.borrow_mut(), rendered.clone())
                });
                (true, old_raw)
            }
        });
        if content_changed {
            if eff_skin == ConsoleSkin::Html && !prev_raw.is_empty() {
                let plan = diff_html_scenes(&prev_raw, &rendered);
                match plan {
                    ScenePatchPlan::NoOp => {}
                    ScenePatchPlan::ReplaceDashboard => {
                        let obs_anchor = capture_obs_log_anchor(&doc, st);
                        let ci_scroll = capture_ci_log_scroll(&doc);
                        let reset_scroll = st.reset_obs_log_scroll.replace(false);
                        dash.set_inner_html(&rendered);
                        restore_obs_log_anchor(&doc, reset_scroll, obs_anchor);
                        restore_ci_log_scroll(&doc, st.follow_log, ci_scroll);
                        restore_focus(&doc, focus_snapshot);
                    }
                    ScenePatchPlan::Patch(_) => {
                        let touches_obs = plan_touches_obs_logs(&plan);
                        let ci_scroll = capture_ci_log_scroll(&doc);
                        let obs_anchor = if touches_obs {
                            capture_obs_log_anchor(&doc, st)
                        } else {
                            None
                        };
                        let reset_scroll = if touches_obs {
                            st.reset_obs_log_scroll.replace(false)
                        } else {
                            false
                        };
                        if !apply_scene_patch(&dash, &plan) {
                            let fallback_anchor = if touches_obs {
                                obs_anchor
                            } else {
                                capture_obs_log_anchor(&doc, st)
                            };
                            let fallback_reset = if touches_obs {
                                reset_scroll
                            } else {
                                st.reset_obs_log_scroll.replace(false)
                            };
                            dash.set_inner_html(&rendered);
                            restore_obs_log_anchor(&doc, fallback_reset, fallback_anchor);
                        } else if touches_obs {
                            restore_obs_log_anchor(&doc, reset_scroll, obs_anchor);
                        }
                        restore_ci_log_scroll(&doc, st.follow_log, ci_scroll);
                        restore_focus(&doc, focus_snapshot);
                    }
                }
            } else {
                let obs_anchor = capture_obs_log_anchor(&doc, st);
                let ci_scroll = capture_ci_log_scroll(&doc);
                let reset_scroll = st.reset_obs_log_scroll.replace(false);
                dash.set_inner_html(&rendered);
                restore_obs_log_anchor(&doc, reset_scroll, obs_anchor);
                restore_ci_log_scroll(&doc, st.follow_log, ci_scroll);
                restore_focus(&doc, focus_snapshot);
            }
        }

        let font_css = crate::components::font_stack_css(st.font);
        let _ = shell.set_attribute("data-crt-font", font_slug(st.font));
        let _ = shell.set_attribute("data-font", font_css);
        let _ = shell.set_attribute(
            "style",
            &format!("--font-crt:{font_css};--font-active:{font_css}"),
        );
        let _ = shell.set_attribute("data-skin", skin_slug(eff_skin));
        let _ = shell.set_attribute(
            "data-lazy-dyslexic",
            if st.lazy_dyslexic_loaded {
                "true"
            } else {
                "false"
            },
        );
        let _ = shell.set_attribute("data-area", st.route.area.slug());
        let _ = shell.set_attribute("data-subview", st.route.subview.slug());
        let _ = shell.set_attribute("data-auth-state", auth_slug);

        if !shell_auth_changed {
            if let Some(font_btn) = doc.get_element_by_id("muconsole-font-toggle") {
                let label = crate::components::font_toggle_label(st.font);
                if font_btn.text_content().as_deref() != Some(label.as_str()) {
                    font_btn.set_text_content(Some(&label));
                }
            }
            if let Some(roles_btn) = doc.get_element_by_id("muconsole-roles-btn") {
                let roles_html = st.format_header_roles_html();
                let roles_key = strip_lease_timer_values(&roles_html);
                let roles_struct_changed = LAST_HEADER_ROLES_KEY.with(|prev| {
                    let mut slot = prev.borrow_mut();
                    if *slot == roles_key {
                        false
                    } else {
                        *slot = roles_key;
                        true
                    }
                });
                if roles_struct_changed {
                    roles_btn.set_inner_html(&roles_html);
                }
                let roles_plain = st.format_header_roles();
                if roles_btn.get_attribute("aria-label").as_deref() != Some(roles_plain.as_str()) {
                    let _ = roles_btn.set_attribute("aria-label", &roles_plain);
                }
            }
            if let Some(auth_link) = doc.get_element_by_id("muconsole-auth-link") {
                let (href, label) = match auth.status {
                    AuthStatus::Anonymous => (st.sign_in_href(), copy::SIGN_IN_LABEL),
                    AuthStatus::AuthorizationDenied
                    | AuthStatus::PasskeyEnrollmentRequired
                    | AuthStatus::Active => (st.sign_out_href(), copy::SIGN_OUT_LABEL),
                    AuthStatus::Unresolved => {
                        if st.session_probe_error().is_some() {
                            (st.sign_out_href(), copy::SIGN_OUT_LABEL)
                        } else {
                            ("#".to_owned(), copy::LOADING_SESSION_TITLE)
                        }
                    }
                };
                if auth_link.get_attribute("href").as_deref() != Some(href.as_str()) {
                    let _ = auth_link.set_attribute("href", &href);
                }
                if auth_link.get_attribute("data-auth-state").as_deref() != Some(auth_slug) {
                    let _ = auth_link.set_attribute("data-auth-state", auth_slug);
                }
                if auth_link.text_content().as_deref() != Some(label) {
                    auth_link.set_text_content(Some(label));
                }
            }
        }
        repaint_lease_timers(st);
        if st.lazy_dyslexic_loaded {
            ensure_dyslexic_stylesheet(&doc);
        }
        sync_live_region(&doc, "muconsole-aria-polite", &st.aria_polite, false);
        sync_live_region(&doc, "muconsole-aria-assertive", &st.aria_assertive, true);
        if let Some(input) = doc
            .get_element_by_id("muconsole-filter")
            .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
        {
            let _ = input.set_attribute("placeholder", filter_placeholder_for_state(st));
            let filter_disabled = !st.is_filter_applicable();
            input.set_disabled(filter_disabled);
            if filter_disabled {
                let _ = input.set_attribute("aria-disabled", "true");
            } else {
                let _ = input.remove_attribute("aria-disabled");
            }
            let is_filter_focused = doc
                .active_element()
                .is_some_and(|el| el.id() == "muconsole-filter");
            if (st.force_filter_input_sync.replace(false) || !is_filter_focused)
                && input.value() != st.filter_query
            {
                input.set_value(&st.filter_query);
            }
        }
    } else if let Some(body) = doc.body() {
        let obs_anchor = capture_obs_log_anchor(&doc, st);
        let reset_scroll = st.reset_obs_log_scroll.replace(false);
        st.force_filter_input_sync.set(false);
        LAST_RENDER.with(|last| *last.borrow_mut() = rendered_key);
        LAST_RENDER_RAW.with(|raw| raw.borrow_mut().clone_from(&rendered));
        let roles_key = strip_lease_timer_values(&st.format_header_roles_html());
        LAST_HEADER_ROLES_KEY.with(|last| *last.borrow_mut() = roles_key);
        let html = render_html_shell(&rendered, st);
        body.set_inner_html(&html);
        sync_live_region(&doc, "muconsole-aria-assertive", &st.aria_assertive, true);
        restore_obs_log_anchor(&doc, reset_scroll, obs_anchor);
        if st.lazy_dyslexic_loaded {
            ensure_dyslexic_stylesheet(&doc);
        }
        restore_focus(&doc, focus_snapshot);
    }
}

fn find_action_attribute(target: &Element) -> Option<(&'static str, String)> {
    let mut cur = Some(target.clone());
    while let Some(el) = cur {
        let el_id = el.id();
        if is_action_root_boundary(&el_id) {
            break;
        }
        if let Some(val) = el.get_attribute("data-control-id") {
            if val.ends_with(":prev") || val.ends_with(":next") {
                return Some(("data-control-id", val));
            }
        }
        for attr in ACTION_ATTRS {
            if let Some(val) = el.get_attribute(attr) {
                return Some((attr, val));
            }
        }
        if let Some(val) = el.get_attribute("data-control-id") {
            if !is_passive_container_control_id(&val) {
                return Some(("data-control-id", val));
            }
        }
        cur = el.parent_element();
    }
    None
}

fn handle_post_action_effects(
    st: &mut ConsoleState,
    cmds: &[UiCommand],
) -> Option<WebAuthnRequest> {
    if let Some(ext) = st.pending_external_url.take() {
        if let Some(win) = web_sys::window() {
            let _ =
                win.open_with_url_and_target_and_features(&ext, "_blank", "noopener,noreferrer");
        }
    }

    for cmd in cmds {
        if let UiCommand::Navigate { ref href } = cmd {
            if let Some(win) = web_sys::window() {
                if href.starts_with("/oauth2/") {
                    if let Ok(Some(session)) = win.session_storage() {
                        let hash = st
                            .stashed_deep_link
                            .clone()
                            .unwrap_or_else(|| format_hash(&st.route));
                        if has_explicit_route(&hash) {
                            let _ = session.set_item(PENDING_HASH_STORAGE_KEY, &hash);
                        }
                    }
                }
                let _ = win.location().set_href(href);
            }
        }
    }

    st.pending_webauthn.take()
}

fn b64url_to_uint8_array(s: &str) -> Uint8Array {
    let bytes = b64url_decode(s);
    Uint8Array::from(bytes.as_slice())
}

fn js_buffer_prop_to_b64url(obj: &JsValue, prop: &str) -> Option<String> {
    let val = Reflect::get(obj, &JsValue::from_str(prop)).ok()?;
    if val.is_undefined() || val.is_null() {
        return None;
    }
    let arr = Uint8Array::new(&val);
    let bytes = arr.to_vec();
    Some(b64url_encode(&bytes))
}

fn decode_credential_descriptor_ids(pk: &JsValue, list_key: &str) {
    let Ok(list_val) = Reflect::get(pk, &JsValue::from_str(list_key)) else {
        return;
    };
    if list_val.is_null() {
        if let Ok(pk_obj) = pk.clone().dyn_into::<Object>() {
            let _ = Reflect::delete_property(&pk_obj, &JsValue::from_str(list_key));
        }
        return;
    }
    let Some(arr) = list_val.dyn_ref::<Array>() else {
        return;
    };
    for i in 0..arr.length() {
        let item = arr.get(i);
        if let Some(id_str) = Reflect::get(&item, &JsValue::from_str("id"))
            .ok()
            .and_then(|v| v.as_string())
        {
            let _ = Reflect::set(
                &item,
                &JsValue::from_str("id"),
                &b64url_to_uint8_array(&id_str),
            );
        }
    }
}

fn extract_challenge_id(raw: &JsValue) -> Option<String> {
    Reflect::get(raw, &JsValue::from_str("challenge_id"))
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn unwrap_public_key_options(raw: &JsValue) -> JsValue {
    if let Ok(opts) = Reflect::get(raw, &JsValue::from_str("options")) {
        if opts.is_object() {
            if let Ok(pk) = Reflect::get(&opts, &JsValue::from_str("publicKey")) {
                if pk.is_object() {
                    return pk;
                }
            }
            return opts;
        }
    }
    Reflect::get(raw, &JsValue::from_str("publicKey"))
        .ok()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| raw.clone())
}

fn prepare_create_public_key(raw: &JsValue) -> JsValue {
    let pk = unwrap_public_key_options(raw);

    if let Some(ch) = Reflect::get(&pk, &JsValue::from_str("challenge"))
        .ok()
        .and_then(|v| v.as_string())
    {
        let _ = Reflect::set(
            &pk,
            &JsValue::from_str("challenge"),
            &b64url_to_uint8_array(&ch),
        );
    }
    if let Ok(user) = Reflect::get(&pk, &JsValue::from_str("user")) {
        if let Some(uid) = Reflect::get(&user, &JsValue::from_str("id"))
            .ok()
            .and_then(|v| v.as_string())
        {
            let _ = Reflect::set(
                &user,
                &JsValue::from_str("id"),
                &b64url_to_uint8_array(&uid),
            );
        }
    }
    decode_credential_descriptor_ids(&pk, "excludeCredentials");

    // #51 invariants: omit authenticatorAttachment, attestation = "none", userVerification = "preferred".
    let _ = Reflect::set(
        &pk,
        &JsValue::from_str("attestation"),
        &JsValue::from_str("none"),
    );
    let auth_sel = Reflect::get(&pk, &JsValue::from_str("authenticatorSelection"))
        .ok()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| Object::new().into());
    if let Ok(auth_obj) = auth_sel.clone().dyn_into::<Object>() {
        let _ = Reflect::delete_property(&auth_obj, &JsValue::from_str("authenticatorAttachment"));
    }
    let _ = Reflect::set(
        &auth_sel,
        &JsValue::from_str("userVerification"),
        &JsValue::from_str("preferred"),
    );
    let _ = Reflect::set(&pk, &JsValue::from_str("authenticatorSelection"), &auth_sel);

    let wrapper = Object::new();
    let _ = Reflect::set(&wrapper, &JsValue::from_str("publicKey"), &pk);
    wrapper.into()
}

fn prepare_get_public_key(raw: &JsValue) -> JsValue {
    let pk = unwrap_public_key_options(raw);
    if let Some(ch) = Reflect::get(&pk, &JsValue::from_str("challenge"))
        .ok()
        .and_then(|v| v.as_string())
    {
        let _ = Reflect::set(
            &pk,
            &JsValue::from_str("challenge"),
            &b64url_to_uint8_array(&ch),
        );
    }
    decode_credential_descriptor_ids(&pk, "allowCredentials");
    let _ = Reflect::set(
        &pk,
        &JsValue::from_str("userVerification"),
        &JsValue::from_str("preferred"),
    );

    let wrapper = Object::new();
    let _ = Reflect::set(&wrapper, &JsValue::from_str("publicKey"), &pk);
    wrapper.into()
}

fn client_extension_results_obj(cred: &JsValue) -> JsValue {
    if let Ok(get_ext) = Reflect::get(cred, &JsValue::from_str("getClientExtensionResults")) {
        if let Ok(fn_ref) = get_ext.dyn_into::<Function>() {
            if let Ok(res) = fn_ref.call0(cred) {
                if res.is_object() {
                    return res;
                }
            }
        }
    }
    Object::new().into()
}

fn serialize_attestation_json(cred: &JsValue) -> Option<String> {
    let out = Object::new();
    let id = Reflect::get(cred, &JsValue::from_str("id")).ok()?;
    let typ = Reflect::get(cred, &JsValue::from_str("type"))
        .ok()
        .filter(|v| v.is_string())
        .unwrap_or_else(|| JsValue::from_str("public-key"));
    let raw_id = js_buffer_prop_to_b64url(cred, "rawId").unwrap_or_default();
    let resp = Reflect::get(cred, &JsValue::from_str("response")).ok()?;
    let client_data = js_buffer_prop_to_b64url(&resp, "clientDataJSON").unwrap_or_default();
    let att_obj = js_buffer_prop_to_b64url(&resp, "attestationObject").unwrap_or_default();

    let resp_out = Object::new();
    let _ = Reflect::set(
        &resp_out,
        &JsValue::from_str("clientDataJSON"),
        &JsValue::from_str(&client_data),
    );
    let _ = Reflect::set(
        &resp_out,
        &JsValue::from_str("attestationObject"),
        &JsValue::from_str(&att_obj),
    );
    if let Ok(get_transports) = Reflect::get(&resp, &JsValue::from_str("getTransports")) {
        if let Ok(fn_ref) = get_transports.dyn_into::<Function>() {
            if let Ok(transports) = fn_ref.call0(&resp) {
                let _ = Reflect::set(&resp_out, &JsValue::from_str("transports"), &transports);
            }
        }
    }

    let _ = Reflect::set(&out, &JsValue::from_str("id"), &id);
    let _ = Reflect::set(
        &out,
        &JsValue::from_str("rawId"),
        &JsValue::from_str(&raw_id),
    );
    let _ = Reflect::set(&out, &JsValue::from_str("type"), &typ);
    let _ = Reflect::set(&out, &JsValue::from_str("response"), &resp_out);
    let _ = Reflect::set(
        &out,
        &JsValue::from_str("extensions"),
        &client_extension_results_obj(cred),
    );
    JSON::stringify(&out).ok().and_then(|s| s.as_string())
}

fn serialize_assertion_json(cred: &JsValue) -> Option<String> {
    let out = Object::new();
    let id = Reflect::get(cred, &JsValue::from_str("id")).ok()?;
    let typ = Reflect::get(cred, &JsValue::from_str("type"))
        .ok()
        .filter(|v| v.is_string())
        .unwrap_or_else(|| JsValue::from_str("public-key"));
    let raw_id = js_buffer_prop_to_b64url(cred, "rawId").unwrap_or_default();
    let resp = Reflect::get(cred, &JsValue::from_str("response")).ok()?;

    let resp_out = Object::new();
    if let Some(cd) = js_buffer_prop_to_b64url(&resp, "clientDataJSON") {
        let _ = Reflect::set(
            &resp_out,
            &JsValue::from_str("clientDataJSON"),
            &JsValue::from_str(&cd),
        );
    }
    if let Some(ad) = js_buffer_prop_to_b64url(&resp, "authenticatorData") {
        let _ = Reflect::set(
            &resp_out,
            &JsValue::from_str("authenticatorData"),
            &JsValue::from_str(&ad),
        );
    }
    if let Some(sig) = js_buffer_prop_to_b64url(&resp, "signature") {
        let _ = Reflect::set(
            &resp_out,
            &JsValue::from_str("signature"),
            &JsValue::from_str(&sig),
        );
    }
    if let Some(uh) = js_buffer_prop_to_b64url(&resp, "userHandle") {
        let _ = Reflect::set(
            &resp_out,
            &JsValue::from_str("userHandle"),
            &JsValue::from_str(&uh),
        );
    }

    let _ = Reflect::set(&out, &JsValue::from_str("id"), &id);
    let _ = Reflect::set(
        &out,
        &JsValue::from_str("rawId"),
        &JsValue::from_str(&raw_id),
    );
    let _ = Reflect::set(&out, &JsValue::from_str("type"), &typ);
    let _ = Reflect::set(&out, &JsValue::from_str("response"), &resp_out);
    let _ = Reflect::set(
        &out,
        &JsValue::from_str("extensions"),
        &client_extension_results_obj(cred),
    );
    JSON::stringify(&out).ok().and_then(|s| s.as_string())
}

fn promise_then(
    p: &Promise,
    on_ok: Closure<dyn FnMut(JsValue) -> JsValue>,
) -> Result<Promise, String> {
    let then_fn = Reflect::get(p.as_ref(), &JsValue::from_str("then"))
        .ok()
        .and_then(|v| v.dyn_into::<Function>().ok())
        .ok_or_else(|| "Promise missing .then".to_owned())?;
    let next = then_fn
        .call1(p.as_ref(), on_ok.as_ref())
        .ok()
        .and_then(|v| v.dyn_into::<Promise>().ok())
        .ok_or_else(|| "Promise .then invocation failed".to_owned())?;
    on_ok.forget();
    Ok(next)
}

fn fetch_json_post(url: &str, body_json: &str) -> Result<Promise, String> {
    let win = web_sys::window().ok_or_else(|| "Window unavailable".to_owned())?;
    let fetch_fn = Reflect::get(&win, &JsValue::from_str("fetch"))
        .ok()
        .and_then(|v| v.dyn_into::<Function>().ok())
        .ok_or_else(|| "window.fetch unavailable".to_owned())?;

    let headers = Object::new();
    let _ = Reflect::set(
        &headers,
        &JsValue::from_str("Content-Type"),
        &JsValue::from_str("application/json"),
    );

    let init = Object::new();
    let _ = Reflect::set(
        &init,
        &JsValue::from_str("method"),
        &JsValue::from_str("POST"),
    );
    let _ = Reflect::set(
        &init,
        &JsValue::from_str("credentials"),
        &JsValue::from_str("same-origin"),
    );
    let _ = Reflect::set(&init, &JsValue::from_str("headers"), &headers);
    let _ = Reflect::set(
        &init,
        &JsValue::from_str("body"),
        &JsValue::from_str(body_json),
    );

    let resp_promise = fetch_fn
        .call2(&win, &JsValue::from_str(url), &init)
        .ok()
        .and_then(|v| v.dyn_into::<Promise>().ok())
        .ok_or_else(|| format!("POST {url} failed to start"))?;

    let url_owned = url.to_owned();
    let on_resp: Closure<dyn FnMut(JsValue) -> JsValue> =
        Closure::once(move |resp: JsValue| -> JsValue {
            let ok = Reflect::get(&resp, &JsValue::from_str("ok"))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !ok {
                let status = Reflect::get(&resp, &JsValue::from_str("status"))
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map_or(0_u16, |n| n as u16);
                if let Ok(text_fn) = Reflect::get(&resp, &JsValue::from_str("text"))
                    .and_then(|v| v.dyn_into::<Function>())
                {
                    if let Ok(text_promise) =
                        text_fn.call0(&resp).and_then(|v| v.dyn_into::<Promise>())
                    {
                        let url_err = url_owned.clone();
                        let on_text: Closure<dyn FnMut(JsValue) -> JsValue> =
                            Closure::once(move |body: JsValue| -> JsValue {
                                let msg = extract_webauthn_http_error(
                                    status,
                                    &url_err,
                                    body.as_string().as_deref(),
                                );
                                Promise::reject(&JsValue::from_str(&msg)).into()
                            });
                        if let Ok(next) = promise_then(&text_promise, on_text) {
                            return next.into();
                        }
                    }
                }
                let fallback = extract_webauthn_http_error(status, &url_owned, None);
                return Promise::reject(&JsValue::from_str(&fallback)).into();
            }
            if let Ok(json_fn) = Reflect::get(&resp, &JsValue::from_str("json"))
                .and_then(|v| v.dyn_into::<Function>())
            {
                if let Ok(p) = json_fn.call0(&resp) {
                    return p;
                }
            }
            Promise::reject(&JsValue::from_str("Invalid JSON response")).into()
        });

    promise_then(&resp_promise, on_resp)
}

fn start_webauthn_ceremony(
    creds: &JsValue,
    is_create: bool,
    start_url: &str,
    start_body: &str,
) -> Result<Promise, String> {
    let options_promise = fetch_json_post(start_url, start_body)?;
    let method_name = if is_create { "create" } else { "get" };
    let cred_fn = Reflect::get(creds, &JsValue::from_str(method_name))
        .and_then(|v| v.dyn_into::<Function>())
        .map_err(|_| format!("navigator.credentials.{method_name} unavailable"))?;

    let creds_for_then = creds.clone();
    let on_options: Closure<dyn FnMut(JsValue) -> JsValue> =
        Closure::once(move |opts: JsValue| -> JsValue {
            let challenge_id = extract_challenge_id(&opts);
            let prepared = if is_create {
                prepare_create_public_key(&opts)
            } else {
                prepare_get_public_key(&opts)
            };
            let cred_promise = match cred_fn.call1(&creds_for_then, &prepared) {
                Ok(v) => match v.dyn_into::<Promise>() {
                    Ok(p) => p,
                    Err(_) => {
                        return Promise::reject(&JsValue::from_str(
                            "WebAuthn API did not return a Promise",
                        ))
                        .into();
                    }
                },
                Err(e) => return Promise::reject(&e).into(),
            };
            let on_cred: Closure<dyn FnMut(JsValue) -> JsValue> =
                Closure::once(move |cred: JsValue| -> JsValue {
                    let serialized = if is_create {
                        serialize_attestation_json(&cred)
                    } else {
                        serialize_assertion_json(&cred)
                    };
                    let Some(cred_json) = serialized else {
                        return Promise::reject(&JsValue::from_str(
                            "Failed to serialize WebAuthn credential",
                        ))
                        .into();
                    };
                    let pair = Array::new();
                    pair.push(&challenge_id.map_or(JsValue::NULL, |c| JsValue::from_str(&c)));
                    pair.push(&JsValue::from_str(&cred_json));
                    pair.into()
                });
            match promise_then(&cred_promise, on_cred) {
                Ok(next) => next.into(),
                Err(msg) => Promise::reject(&JsValue::from_str(&msg)).into(),
            }
        });

    promise_then(&options_promise, on_options)
}

fn unpack_ceremony_pair(pair: &JsValue) -> Option<(Option<String>, String)> {
    let arr = pair.dyn_ref::<Array>()?;
    let challenge_id = arr.get(0).as_string();
    let cred_json = arr.get(1).as_string()?;
    Some((challenge_id, cred_json))
}

fn js_error_message(err: &JsValue) -> String {
    if let Some(s) = err.as_string() {
        return s;
    }
    let name = Reflect::get(err, &JsValue::from_str("name"))
        .ok()
        .and_then(|v| v.as_string());
    let msg = Reflect::get(err, &JsValue::from_str("message"))
        .ok()
        .and_then(|v| v.as_string());
    if name.is_some() || msg.is_some() {
        return format_webauthn_js_error(name.as_deref(), msg.as_deref());
    }
    JSON::stringify(err)
        .ok()
        .and_then(|s| s.as_string())
        .unwrap_or_else(|| format_webauthn_js_error(None, None))
}

fn report_webauthn_error(state: &Rc<RefCell<ConsoleState>>, msg: &str) {
    console::warn_2(
        &JsValue::from_str("muconsole: WebAuthn ceremony failed"),
        &JsValue::from_str(msg),
    );
    if let Ok(mut st) = state.try_borrow_mut() {
        st.on_webauthn_error(msg);
        repaint(&st);
    }
}

fn spawn_webauthn(state: Rc<RefCell<ConsoleState>>, worker: Worker, req: WebAuthnRequest) {
    let Some(win) = web_sys::window() else {
        return;
    };
    let origin = win.location().origin().unwrap_or_default();
    let Ok(nav) = Reflect::get(&win, &JsValue::from_str("navigator")) else {
        report_webauthn_error(&state, "Browser navigator unavailable");
        return;
    };
    let Ok(creds) = Reflect::get(&nav, &JsValue::from_str("credentials")) else {
        report_webauthn_error(&state, "WebAuthn unavailable in this browser context");
        return;
    };
    if creds.is_undefined() || creds.is_null() {
        report_webauthn_error(&state, "WebAuthn unavailable in this browser context");
        return;
    }

    let reg_url = format!("{origin}{}", paths::AUTH_PASSKEYS_REGISTER_START);
    let elevate_url = format!("{origin}{}", paths::AUTH_ELEVATE_START);

    let ceremony_promise = match &req {
        WebAuthnRequest::RegisterPasskey {
            label,
            requires_step_up: false,
        } => {
            let body = register_start_body(label.as_deref(), None, None);
            start_webauthn_ceremony(&creds, true, &reg_url, &body)
        }
        WebAuthnRequest::RegisterPasskey {
            label,
            requires_step_up: true,
        } => {
            let label_for_step = label.clone();
            let creds_for_step = creds.clone();
            let reg_url_for_step = reg_url;
            start_webauthn_ceremony(&creds, false, &elevate_url, passkey_manage_start_body())
                .and_then(|step_promise| {
                    let on_step_up: Closure<dyn FnMut(JsValue) -> JsValue> =
                        Closure::once(move |pair: JsValue| -> JsValue {
                            let Some((step_cid, step_cred_json)) = unpack_ceremony_pair(&pair)
                            else {
                                return Promise::reject(&JsValue::from_str(
                                    "Missing step-up assertion payload",
                                ))
                                .into();
                            };
                            let body = register_start_body(
                                label_for_step.as_deref(),
                                step_cid.as_deref(),
                                Some(&step_cred_json),
                            );
                            match start_webauthn_ceremony(
                                &creds_for_step,
                                true,
                                &reg_url_for_step,
                                &body,
                            ) {
                                Ok(next) => next.into(),
                                Err(msg) => Promise::reject(&JsValue::from_str(&msg)).into(),
                            }
                        });
                    promise_then(&step_promise, on_step_up)
                })
        }
        WebAuthnRequest::ElevateTimedRole { role_id } => {
            start_webauthn_ceremony(&creds, false, &elevate_url, &elevate_start_body(role_id))
        }
        WebAuthnRequest::RenewTimedRole { role_id } => {
            let renew_url = format!("{origin}{}", paths::role_renew_start(role_id));
            start_webauthn_ceremony(&creds, false, &renew_url, &renew_start_body(role_id))
        }
        WebAuthnRequest::RemovePasskey { .. } => {
            start_webauthn_ceremony(&creds, false, &elevate_url, passkey_manage_start_body())
        }
    };

    let ceremony_promise = match ceremony_promise {
        Ok(p) => p,
        Err(msg) => {
            report_webauthn_error(&state, &msg);
            return;
        }
    };

    let worker_for_done = worker;
    let state_for_done = Rc::clone(&state);
    let on_done: Closure<dyn FnMut(JsValue)> = Closure::once(move |pair: JsValue| {
        let Some((challenge_id, cred_json)) = unpack_ceremony_pair(&pair) else {
            report_webauthn_error(&state_for_done, "Missing WebAuthn credential payload");
            return;
        };
        let envelope = wrap_credential_envelope_json(challenge_id.as_deref(), &cred_json);
        match req {
            WebAuthnRequest::RegisterPasskey { label, .. } => send(
                &worker_for_done,
                &UiCommand::EnrollPasskey {
                    label,
                    attestation_json: envelope,
                },
            ),
            WebAuthnRequest::ElevateTimedRole { role_id } => send(
                &worker_for_done,
                &UiCommand::ElevateWithPasskey {
                    role_id,
                    assertion_json: envelope,
                },
            ),
            WebAuthnRequest::RenewTimedRole { role_id } => send(
                &worker_for_done,
                &UiCommand::RenewRoleWithPasskey {
                    role_id,
                    assertion_json: envelope,
                },
            ),
            WebAuthnRequest::RemovePasskey { credential_id } => send(
                &worker_for_done,
                &UiCommand::RemovePasskey {
                    credential_id,
                    step_up_assertion_json: envelope,
                },
            ),
        }
    });
    let state_for_err = state;
    let on_err: Closure<dyn FnMut(JsValue)> = Closure::once(move |err: JsValue| {
        let msg = js_error_message(&err);
        report_webauthn_error(&state_for_err, &msg);
    });

    let _ = ceremony_promise.then2(&on_done, &on_err);
    on_done.forget();
    on_err.forget();
}

fn trap_dialog_tab(doc: &web_sys::Document, ev: &KeyboardEvent) -> bool {
    let Some(list) = query_selector_all(
        doc,
        "#muconsole-dashboard dialog[open] button:not([disabled]), \
         #muconsole-dashboard dialog[open] input:not([disabled]), \
         #muconsole-dashboard dialog[open] a[href], \
         #muconsole-dashboard dialog[open] select:not([disabled]), \
         #muconsole-dashboard dialog[open] textarea:not([disabled]), \
         #muconsole-dashboard dialog[open] [tabindex]:not([tabindex='-1']), \
         #muconsole-dashboard [role='dialog'] button:not([disabled]), \
         #muconsole-dashboard [role='dialog'] input:not([disabled]), \
         #muconsole-dashboard [role='dialog'] a[href], \
         #muconsole-dashboard [role='dialog'] select:not([disabled]), \
         #muconsole-dashboard [role='dialog'] textarea:not([disabled]), \
         #muconsole-dashboard [role='dialog'] [tabindex]:not([tabindex='-1'])",
    ) else {
        return false;
    };
    let len = list.length();
    if len == 0 {
        return false;
    }
    let first = list.get(0).dyn_into::<HtmlElement>().ok();
    let last = list.get(len - 1).dyn_into::<HtmlElement>().ok();
    let active = doc
        .active_element()
        .and_then(|e| e.dyn_into::<HtmlElement>().ok());

    ev.prevent_default();
    if ev.shift_key() {
        let on_first = active
            .as_ref()
            .zip(first.as_ref())
            .is_some_and(|(a, f)| Object::is(a.as_ref(), f.as_ref()));
        if on_first || active.is_none() {
            if let Some(el) = last {
                let _ = el.focus();
            }
        } else {
            for idx in (1..len).rev() {
                if active
                    .as_ref()
                    .is_some_and(|a| Object::is(&list.get(idx), a.as_ref()))
                {
                    if let Ok(prev) = list.get(idx - 1).dyn_into::<HtmlElement>() {
                        let _ = prev.focus();
                    }
                    break;
                }
            }
        }
    } else {
        let on_last = active
            .as_ref()
            .zip(last.as_ref())
            .is_some_and(|(a, l)| Object::is(a.as_ref(), l.as_ref()));
        if on_last || active.is_none() {
            if let Some(el) = first {
                let _ = el.focus();
            }
        } else {
            for idx in 0..(len - 1) {
                if active
                    .as_ref()
                    .is_some_and(|a| Object::is(&list.get(idx), a.as_ref()))
                {
                    if let Ok(next) = list.get(idx + 1).dyn_into::<HtmlElement>() {
                        let _ = next.focus();
                    }
                    break;
                }
            }
        }
    }
    true
}

/// Spawn the worker and wire the message and DOM interaction bridges.
pub fn start() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let location = window.location();
    let raw_search = location.search().unwrap_or_default();
    let mut hash = location.hash().unwrap_or_default();

    let (invite_from_url, clean_search) = extract_invite_token(&raw_search);
    if let Some(ref token) = invite_from_url {
        if let Ok(Some(storage)) = window.session_storage() {
            let _ = storage.set_item(PENDING_INVITE_STORAGE_KEY, token);
        }
        if let Ok(history) = window.history() {
            let pathname = location.pathname().unwrap_or_else(|_| "/".into());
            let clean_url = format!("{pathname}{clean_search}{hash}");
            let _ = history.replace_state_with_url(&JsValue::NULL, "", Some(&clean_url));
        }
    }

    let stored_invite = invite_from_url.or_else(|| {
        window
            .session_storage()
            .ok()
            .flatten()
            .and_then(|s| s.get_item(PENDING_INVITE_STORAGE_KEY).ok().flatten())
            .filter(|t| !t.is_empty())
    });

    let stored_pending_hash = window
        .session_storage()
        .ok()
        .flatten()
        .and_then(|s| s.get_item(PENDING_HASH_STORAGE_KEY).ok().flatten())
        .filter(|h| has_explicit_route(h));
    if !has_explicit_route(&hash) {
        if let Some(ref saved) = stored_pending_hash {
            hash.clone_from(saved);
        }
    }

    let stored_repo = window
        .local_storage()
        .ok()
        .flatten()
        .and_then(|s| s.get_item(REPO_STORAGE_KEY).ok().flatten());
    let cfg = WorkerConfig::from_query(&clean_search, &location.origin().unwrap_or_default())
        .with_preferred_repo(stored_repo.as_deref());
    let state = Rc::new(RefCell::new(ConsoleState::new()));
    {
        let stored_font = window
            .local_storage()
            .ok()
            .flatten()
            .and_then(|s| s.get_item(FONT_STORAGE_KEY).ok().flatten());
        let stored_skin = window
            .local_storage()
            .ok()
            .flatten()
            .and_then(|s| s.get_item(SKIN_STORAGE_KEY).ok().flatten());

        let mut st = state.borrow_mut();
        st.set_viewport(window_viewport(&window), SafeArea::ZERO);
        st.init_from_env(&hash, &raw_search, stored_font.as_deref());
        st.restore_stored_skin(&raw_search, stored_skin.as_deref());
        if st.pending_invite.is_none() {
            st.pending_invite.clone_from(&stored_invite);
        }
        if st.stashed_deep_link.is_none() {
            st.stashed_deep_link = stored_pending_hash;
        }
        sync_browser_state(&mut st);
        repaint(&st);
    }

    let worker = match Worker::new(WORKER_URL) {
        Ok(w) => w,
        Err(e) => {
            console::error_2(&JsValue::from_str("muconsole: worker spawn failed"), &e);
            return;
        }
    };

    {
        let st = state.borrow();
        send(&worker, &UiCommand::Configure(cfg));
        send(&worker, &UiCommand::SetCrtFont(st.font));
        send(&worker, &UiCommand::SetSkin(st.skin));
        if let Some(token) = stored_invite {
            send(&worker, &UiCommand::RedeemInvite { token });
        }
        send(&worker, &UiCommand::Subscribe(st.route.clone()));
    }

    let state_for_msg = Rc::clone(&state);
    let worker_for_msg = worker.clone();
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let data = ev.data();
        let bytes = data
            .dyn_ref::<ArrayBuffer>()
            .map(|b| Uint8Array::new(b).to_vec())
            .unwrap_or_default();
        let mut st = state_for_msg.borrow_mut();
        match st.on_worker_frame(&bytes) {
            ClientUpdate::ReloadRequired { expected, found } => {
                show_banner(&reload_banner_text(expected, found));
            }
            ClientUpdate::View => {
                if st.is_operator() && st.pending_invite.take().is_some() {
                    if let Some(Ok(Some(storage))) = web_sys::window().map(|w| w.session_storage())
                    {
                        let _ = storage.remove_item(PENDING_INVITE_STORAGE_KEY);
                    }
                }
                if st.route_sync_dirty {
                    send(&worker_for_msg, &UiCommand::Subscribe(st.route.clone()));
                }
                sync_browser_state(&mut st);
                if should_defer_repaint() {
                    DEFERRED_REPAINT.with(|d| d.set(true));
                } else {
                    repaint(&st);
                }
            }
            ClientUpdate::LeaseTimers => {
                repaint_lease_timers(&st);
            }
            ClientUpdate::Ready(_)
            | ClientUpdate::Connection(_)
            | ClientUpdate::Badges(_)
            | ClientUpdate::Error(_) => {
                if should_defer_repaint() {
                    DEFERRED_REPAINT.with(|d| d.set(true));
                } else {
                    repaint(&st);
                }
            }
            ClientUpdate::Heartbeat => {}
        }
    });
    worker.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();

    // Window resize listener.
    {
        let state_for_resize = Rc::clone(&state);
        let on_resize = Closure::<dyn FnMut()>::new(move || {
            let mut st = state_for_resize.borrow_mut();
            if let Some(win) = web_sys::window() {
                st.set_viewport(window_viewport(&win), SafeArea::ZERO);
            }
            repaint(&st);
        });
        let _ =
            window.add_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref());
        on_resize.forget();
    }

    // Window hashchange + popstate listeners for URL hashes and Back/Forward history.
    {
        let state_for_hash = Rc::clone(&state);
        let worker_for_hash = worker.clone();
        let on_route_change = Closure::<dyn FnMut()>::new(move || {
            let Some(win) = web_sys::window() else {
                return;
            };
            let hash = win.location().hash().unwrap_or_default();
            let mut st = state_for_hash.borrow_mut();
            if format_hash(&st.route) != hash {
                st.apply_hash(&hash);
                send(&worker_for_hash, &UiCommand::Subscribe(st.route.clone()));
                sync_browser_state(&mut st);
                repaint(&st);
            }
        });
        let _ = window.add_event_listener_with_callback(
            "hashchange",
            on_route_change.as_ref().unchecked_ref(),
        );
        let _ = window
            .add_event_listener_with_callback("popstate", on_route_change.as_ref().unchecked_ref());
        on_route_change.forget();
    }

    // Document DOM interactions.
    if let Some(doc) = window.document() {
        // Explicit user pointer activity resets Timed idle_timer without full-DOM replacement.
        {
            let state_for_ptr = Rc::clone(&state);
            let worker_for_ptr = worker.clone();
            let on_pointer = Closure::<dyn FnMut(Event)>::new(move |_ev: Event| {
                POINTER_DOWN_AT_MS.with(|slot| *slot.borrow_mut() = Some(now_ms()));
                let mut st = state_for_ptr.borrow_mut();
                let cmds = st.on_explicit_user_activity(now_ms());
                if !cmds.is_empty() {
                    send_all(&worker_for_ptr, &cmds);
                    repaint_lease_timers(&st);
                }
            });
            let _ = doc.add_event_listener_with_callback(
                "pointerdown",
                on_pointer.as_ref().unchecked_ref(),
            );
            on_pointer.forget();
        }

        // Flush any background worker repaint deferred during pointerdown -> pointerup.
        {
            let state_for_up = Rc::clone(&state);
            let on_pointer_end = Closure::<dyn FnMut(Event)>::new(move |_ev: Event| {
                POINTER_DOWN_AT_MS.with(|slot| *slot.borrow_mut() = None);
                if DEFERRED_REPAINT.with(|d| d.get()) {
                    let state_for_flush = Rc::clone(&state_for_up);
                    let flush = Closure::once(move || {
                        if web_sys::window().is_some_and(|w| has_active_text_selection(&w)) {
                            return;
                        }
                        if DEFERRED_REPAINT.with(|d| d.replace(false)) {
                            let st = state_for_flush.borrow();
                            repaint(&st);
                        }
                    });
                    if let Some(win) = web_sys::window() {
                        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
                            flush.as_ref().unchecked_ref(),
                            0,
                        );
                    }
                    flush.forget();
                }
            });
            let _ = doc.add_event_listener_with_callback(
                "pointerup",
                on_pointer_end.as_ref().unchecked_ref(),
            );
            let _ = doc.add_event_listener_with_callback(
                "pointercancel",
                on_pointer_end.as_ref().unchecked_ref(),
            );
            on_pointer_end.forget();
        }

        // Click delegation.
        {
            let state_for_click = Rc::clone(&state);
            let worker_for_click = worker.clone();
            let on_click = Closure::<dyn FnMut(MouseEvent)>::new(move |ev: MouseEvent| {
                POINTER_DOWN_AT_MS.with(|slot| *slot.borrow_mut() = None);
                let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                    return;
                };
                if let Some((attr, val)) = find_action_attribute(&target) {
                    DEFERRED_REPAINT.with(|d| d.set(false));
                    let maybe_webauthn = {
                        let mut st = state_for_click.borrow_mut();
                        let now = now_ms();
                        let mut cmds = st.on_explicit_user_activity(now);
                        if val == "btn-copy-inv" {
                            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                                if copy_invite_url_from_target(&doc, &target).is_some() {
                                    st.aria_polite = "Invite URL copied".into();
                                }
                            }
                        } else {
                            let action_cmds = st.on_dom_action(attr, &val, ev.shift_key(), now);
                            cmds.extend(action_cmds);
                        }
                        let req = handle_post_action_effects(&mut st, &cmds);
                        send_all(&worker_for_click, &cmds);
                        sync_browser_state(&mut st);
                        repaint(&st);
                        req
                    };
                    schedule_debounce_if_needed(&state_for_click, &worker_for_click);
                    if let Some(req) = maybe_webauthn {
                        spawn_webauthn(Rc::clone(&state_for_click), worker_for_click.clone(), req);
                    }
                } else if DEFERRED_REPAINT.with(|d| d.get()) {
                    if web_sys::window().is_some_and(|w| has_active_text_selection(&w)) {
                        return;
                    }
                    DEFERRED_REPAINT.with(|d| d.set(false));
                    let st = state_for_click.borrow();
                    repaint(&st);
                }
            });
            let _ =
                doc.add_event_listener_with_callback("click", on_click.as_ref().unchecked_ref());
            on_click.forget();
        }

        // Keyboard + modal focus trap + Escape gate + explicit user activity.
        {
            let state_for_key = Rc::clone(&state);
            let worker_for_key = worker.clone();
            let on_keydown = Closure::<dyn FnMut(KeyboardEvent)>::new(move |ev: KeyboardEvent| {
                let key = ev.key();
                let target_id = ev
                    .target()
                    .and_then(|t| t.dyn_into::<Element>().ok())
                    .map(|el| el.id())
                    .unwrap_or_default();
                let target_is_input = matches!(
                    target_id.as_str(),
                    "muconsole-filter"
                        | "muconsole-profile-display-name"
                        | "muconsole-ab-rollback-note"
                        | "muconsole-risk-phrase"
                );

                {
                    let mut st = state_for_key.borrow_mut();
                    let now = now_ms();
                    let activity_cmds = st.on_explicit_user_activity(now);
                    if !activity_cmds.is_empty() {
                        send_all(&worker_for_key, &activity_cmds);
                    }

                    if st.active_dialog().is_some() {
                        if key == "Tab" {
                            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                                let _ = trap_dialog_tab(&doc, &ev);
                            }
                            return;
                        }
                        if key == "Escape" {
                            ev.prevent_default();
                            if let Some(cmd) = st.on_key("Escape", ev.shift_key(), now) {
                                send(&worker_for_key, &cmd);
                            }
                            sync_browser_state(&mut st);
                            repaint(&st);
                            return;
                        }
                    } else if target_id == "muconsole-filter" {
                        st.filter_focused = true;
                    }
                }

                if target_is_input && key != "Escape" {
                    if key == "Enter" && target_id == "muconsole-filter" {
                        ev.prevent_default();
                        let mut st = state_for_key.borrow_mut();
                        if let Some(cmd) = st.submit_filter_now() {
                            send(&worker_for_key, &cmd);
                        }
                        sync_browser_state(&mut st);
                        repaint(&st);
                    }
                    return;
                }

                if key == "/" && !target_is_input && state_for_key.borrow().is_filter_applicable() {
                    ev.prevent_default();
                    if let Some(input) = web_sys::window()
                        .and_then(|w| w.document())
                        .and_then(|d| d.get_element_by_id("muconsole-filter"))
                        .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
                    {
                        let _ = input.focus();
                    }
                }

                let mut st = state_for_key.borrow_mut();
                if let Some(cmd) = st.on_key(&key, ev.shift_key(), now_ms()) {
                    send(&worker_for_key, &cmd);
                }
                if key == "Escape" && target_is_input {
                    if let Some(input) = web_sys::window()
                        .and_then(|w| w.document())
                        .and_then(|d| d.get_element_by_id(&target_id))
                        .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
                    {
                        let _ = input.blur();
                    }
                }
                sync_browser_state(&mut st);
                repaint(&st);
                drop(st);
                schedule_debounce_if_needed(&state_for_key, &worker_for_key);
            });
            let _ = doc
                .add_event_listener_with_callback("keydown", on_keydown.as_ref().unchecked_ref());
            on_keydown.forget();
        }

        // Input bindings: filter box + modal inputs (`display_name`, A|B rollback note, risk confirm).
        {
            let state_for_input = Rc::clone(&state);
            let on_input = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
                let Some(input) = ev
                    .target()
                    .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                else {
                    return;
                };
                let id = input.id();
                let val = input.value();
                let mut st = state_for_input.borrow_mut();
                match id.as_str() {
                    "muconsole-filter" => {
                        st.set_filter_query(&val, now_ms());
                        sync_browser_state(&mut st);
                        repaint(&st);
                    }
                    "muconsole-profile-display-name" => {
                        st.profile_display_name_draft = val;
                    }
                    "muconsole-ab-rollback-note" => {
                        st.platform_form.ab_rollback_note = val;
                    }
                    "muconsole-risk-phrase" => {
                        st.set_risk_confirm_input(&val);
                        repaint(&st);
                    }
                    _ => {}
                }
            });
            let _ =
                doc.add_event_listener_with_callback("input", on_input.as_ref().unchecked_ref());
            on_input.forget();
        }

        // Wheel pagination on selector bars and data screens.
        {
            let state_for_wheel = Rc::clone(&state);
            let worker_for_wheel = worker.clone();
            let on_wheel = Closure::<dyn FnMut(WheelEvent)>::new(move |ev: WheelEvent| {
                let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                    return;
                };
                let in_top_bar = target
                    .closest("[data-control-id='c2-top-bar'], [data-repo-step]")
                    .ok()
                    .flatten()
                    .is_some();
                let in_screen = target
                    .closest("[data-cols][data-rows]")
                    .ok()
                    .flatten()
                    .is_some();
                if !in_top_bar && !in_screen {
                    return;
                }
                ev.prevent_default();
                let delta = if ev.delta_y() > 0.0 { 1 } else { -1 };
                let mut st = state_for_wheel.borrow_mut();
                let now = now_ms();
                let _ = st.on_explicit_user_activity(now);
                if in_top_bar {
                    if ev.shift_key() {
                        st.rotate_inner(delta, now);
                    } else {
                        st.rotate_outer(delta, now);
                    }
                } else if target
                    .closest("[data-control-id='ci-job-detail-screen']")
                    .ok()
                    .flatten()
                    .is_some()
                {
                    let _ = st.activate_target(if delta < 0 {
                        "ci-log-page-prev"
                    } else {
                        "ci-log-page-next"
                    });
                } else {
                    st.step_active_page(delta);
                }
                sync_browser_state(&mut st);
                repaint(&st);
                drop(st);
                schedule_debounce_if_needed(&state_for_wheel, &worker_for_wheel);
            });
            let _ =
                doc.add_event_listener_with_callback("wheel", on_wheel.as_ref().unchecked_ref());
            on_wheel.forget();
        }

        // Capture-phase scroll listener on OBS > Logs viewport for bidirectional infinite scrolling.
        {
            let state_for_scroll = Rc::clone(&state);
            let worker_for_scroll = worker.clone();
            let on_scroll = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
                let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                    return;
                };
                let is_obs_log_lines = target
                    .get_attribute("class")
                    .is_some_and(|c| c.split_whitespace().any(|t| t == "mu-log-lines"))
                    && target
                        .closest(".mu-log-viewer[data-component-id='obs-logs-viewer']")
                        .ok()
                        .flatten()
                        .is_some();
                if !is_obs_log_lines {
                    return;
                }
                let now = now_ms();
                let (prev_ms, prev_start, prev_len, prev_dir) =
                    LAST_OBS_SCROLL_TRIGGER.with(Cell::get);
                if now.saturating_sub(prev_ms) < 150 {
                    return;
                }
                let mut st = state_for_scroll.borrow_mut();
                let Some((
                    window_start_index,
                    entries_len,
                    has_older,
                    loading_older,
                    has_newer,
                    loading_newer,
                )) = st.client.view().map(|v| {
                    (
                        v.observe.log_window.window_start_index,
                        v.observe.logs.len(),
                        v.observe.log_window.has_older,
                        v.observe.log_window.loading_older,
                        v.observe.log_window.has_newer,
                        v.observe.log_window.loading_newer,
                    )
                })
                else {
                    return;
                };
                let scroll_top = target.scroll_top();
                let client_height = target.client_height();
                let scroll_height = target.scroll_height();
                let (dir, cmd) = if scroll_height > client_height
                    && scroll_top + client_height >= scroll_height.saturating_sub(160)
                    && has_older
                    && !loading_older
                {
                    (1_i8, UiCommand::LoadOlderObsLogs)
                } else if scroll_top <= 160 && has_newer && !loading_newer && window_start_index > 0
                {
                    (-1_i8, UiCommand::LoadNewerObsLogs)
                } else {
                    return;
                };
                if prev_dir == dir
                    && prev_start == window_start_index
                    && prev_len == entries_len
                    && now.saturating_sub(prev_ms) < 600
                {
                    return;
                }
                LAST_OBS_SCROLL_TRIGGER.with(|slot| {
                    slot.set((now, window_start_index, entries_len, dir));
                });
                let activity_cmds = st.on_explicit_user_activity(now);
                if !activity_cmds.is_empty() {
                    send_all(&worker_for_scroll, &activity_cmds);
                    repaint_lease_timers(&st);
                }
                send(&worker_for_scroll, &cmd);
            });
            let _ = doc.add_event_listener_with_callback_and_bool(
                "scroll",
                on_scroll.as_ref().unchecked_ref(),
                true,
            );
            on_scroll.forget();
        }

        // Flush deferred background repaints once an active text selection collapses.
        {
            let state_for_sel = Rc::clone(&state);
            let on_selectionchange = Closure::<dyn FnMut(Event)>::new(move |_ev: Event| {
                if !DEFERRED_REPAINT.with(|d| d.get()) || is_pointer_press_active() {
                    return;
                }
                if web_sys::window().is_some_and(|w| has_active_text_selection(&w)) {
                    return;
                }
                if DEFERRED_REPAINT.with(|d| d.replace(false)) {
                    let st = state_for_sel.borrow();
                    repaint(&st);
                }
            });
            let _ = doc.add_event_listener_with_callback(
                "selectionchange",
                on_selectionchange.as_ref().unchecked_ref(),
            );
            on_selectionchange.forget();
        }

        // Tab visibility throttling.
        {
            let w = worker.clone();
            let on_visibility = Closure::<dyn FnMut()>::new(move || {
                let hidden = web_sys::window()
                    .and_then(|w| w.document())
                    .is_some_and(|d| d.hidden());
                send(&w, &UiCommand::SetVisibility { hidden });
            });
            let _ = doc.add_event_listener_with_callback(
                "visibilitychange",
                on_visibility.as_ref().unchecked_ref(),
            );
            on_visibility.forget();
        }
    }

    // Event-driven rotary & filter debounce timer (no permanent idle interval).
    schedule_debounce_if_needed(&state, &worker);

    WORKER.with(|slot| *slot.borrow_mut() = Some(worker));
}
