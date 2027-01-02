#![forbid(unsafe_code)]
//! What a form sends: the entry list of HTML's "construct the entry list", and its encodings.
use crate::blob_js::{multipart, BlobData, FormDataEntry, FormDataState};
use crate::charset::Charset;
use crate::dom_adapter::{directionality, is_checked, is_disabled};
use crate::events_js::{dispatch, LiveEvent};
use crate::form_build::{control_value, input_type, is_text_control};
use crate::interaction::{form_owner, is_labelable};
use crate::js_host::{field, with_host, HostClass, WebHost};
use makepad_js::{error::JsResult, JsContext, JsValue};
use makepad_web_css::Direction;
use makepad_web_dom::NodeId;
use std::borrow::Cow;

pub(crate) type EntryList = Vec<(String, FormDataEntry)>;

/// The entries of the controls of `form`, in tree order. `charset` is what `_charset_` tells.
pub(crate) fn form_entries(h: &mut WebHost, form: NodeId, submitter: Option<NodeId>, charset: Charset) -> EntryList {
    let mut entries = EntryList::new();
    let dom = &h.page.dom;
    let root = dom.subtree_root(form);
    let controls: Vec<NodeId> = dom.descendants(root).filter(|&n| {
        dom.element_data(n).is_some_and(|e| is_labelable(e) || e.is_html("input") || e.form_associated)
            && form_owner(dom, root, n) == Some(form) && !is_disabled(dom, n)
            && !dom.ancestors(n).any(|a| dom.element_data(a).is_some_and(|e| e.is_html("datalist")))
    }).collect();
    for node in controls {
        let Some(data) = h.page.dom.element_data(node) else { continue };
        let kind = if data.is_html("input") { input_type(data) } else { data.tag.to_string() };
        let name = data.attr("name").unwrap_or("").to_owned();
        if data.form_associated {
            entries.extend(h.custom_elements.internals.get(&node).map(|i| i.entries(&name)).unwrap_or_default());
            continue;
        }
        if kind == "image" {
            if submitter != Some(node) { continue; }
            let (x, y) = h.attrs.image_submit_coords.get(&node).copied().unwrap_or_default();
            let prefix = if name.is_empty() { name } else { name + "." };
            entries.push((format!("{prefix}x"), FormDataEntry::Text(x.to_string())));
            entries.push((format!("{prefix}y"), FormDataEntry::Text(y.to_string())));
            continue;
        }
        if name.is_empty() { continue; }
        let value = match kind.as_str() {
            "select" => {
                let chosen = crate::html_controls::selected_options(h, node);
                let dom = &h.page.dom;
                entries.extend(chosen.into_iter().filter(|&n| !is_disabled(dom, n))
                    .map(|n| (name.clone(), FormDataEntry::Text(crate::html_controls::option_value(dom, n)))));
                continue;
            }
            "checkbox" | "radio" if is_checked(data) => data.attr("value").unwrap_or("on").to_owned(),
            "checkbox" | "radio" | "button" | "submit" | "reset" if submitter != Some(node) => continue,
            "file" => {
                if let Some(chosen) = h.attrs.chosen_files.get(&node).filter(|c| !c.is_empty()) {
                    entries.extend(chosen.entries().map(|file| (name.clone(), file)));
                    continue;
                }
                let mut none = BlobData::new(Vec::new(), "application/octet-stream");
                none.name = Some(String::new());
                entries.push((name, FormDataEntry::File { data: none, obj: None }));
                continue;
            }
            "hidden" if name.eq_ignore_ascii_case("_charset_") => charset.name().to_owned(),
            "textarea" => control_value(&h.page.dom, node).replace("\r\n", "\n").replace('\r', "\n"),
            _ => control_value(&h.page.dom, node),
        };
        let direction = data.attr("dirname").filter(|d| !d.is_empty() && (is_text_control(data) || kind == "hidden"))
            .map(|d| (d.to_owned(), if directionality(&h.page.dom, node) == Direction::Rtl { "rtl" } else { "ltr" }));
        entries.push((name, FormDataEntry::Text(value)));
        entries.extend(direction.map(|(name, dir)| (name, FormDataEntry::Text(dir.to_owned()))));
    }
    entries
}

/// The entries of `form` once its `formdata` listeners saw and changed them, or `None` while
/// such a listener is asking. Their files stay rooted until the caller resets its mark.
pub(crate) fn construct_entry_list(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>, charset: Charset) -> JsResult<Option<EntryList>> {
    let Some((id, target, event)) = with_host(cx, |vm, h| {
        if !h.attrs.listing_entries.insert(form) { return Ok(None); }
        let (entries, id) = (form_entries(h, form, submitter, charset), h.fresh_id());
        h.host_form_data.insert(id, FormDataState { entries });
        let data = h.alloc(vm, HostClass::FormData, id, vec![]);
        let target = h.wrap_node(vm, form);
        let (_, event) = h.new_event(vm, "FormDataEvent", LiveEvent::new("formdata", true, false, JsValue::NULL));
        field(vm, event.as_obj().unwrap(), "formData", data);
        vm.temp_roots.extend([data, target, event]);
        Ok(Some((id, target, event)))
    })? else { return Ok(None) };
    let fired = dispatch(cx, target, event);
    let entries = with_host(cx, |vm, h| {
        h.attrs.listing_entries.remove(&form);
        let entries = h.host_form_data[&id].entries.clone();
        for (_, entry) in &entries {
            if let FormDataEntry::File { obj: Some(file), .. } = entry { vm.temp_roots.push(JsValue::from_obj(*file)); }
        }
        Ok(entries)
    })?;
    fired.map(|_| Some(entries))
}

/// The part of submitting `form` that script sees: `submit` with its `submitter` where `event`
/// is asked for, then the entry list. `None` when nothing is to be sent.
pub(crate) fn begin_submission(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>, event: bool) -> JsResult<Option<EntryList>> {
    let can_navigate = |cx: &mut JsContext| with_host(cx, |_, h| Ok(h.is_in_active_doc(form)
        && !h.attrs.listing_entries.contains(&form) && h.sandbox_allows(h.owner_document(form), "allow-forms")));
    if !can_navigate(cx)? { return Ok(None); }
    let entries = cx.with_temp_roots(|cx| {
        if event {
            let skip = with_host(cx, |_, h| Ok(h.page.dom.has_attr(form, "novalidate")
                || submitter.is_some_and(|s| h.page.dom.has_attr(s, "formnovalidate"))))?;
            if !skip && !crate::form_build::report_validity(cx, form)? { return Ok(None); }
        }
        if event && !(fire_submit(cx, form, submitter)? && can_navigate(cx)?) { return Ok(None); }
        let charset = with_host(cx, |_, h| Ok(submission_charset(h, form)))?;
        let entries = construct_entry_list(cx, form, submitter, charset)?;
        if !can_navigate(cx)? || close_dialog(cx, form, submitter)? { return Ok(None); }
        Ok(entries)
    })?;
    // The script objects of the files are not needed any more.
    Ok(entries.map(|list| list.into_iter().map(|(name, entry)| (name, match entry {
        FormDataEntry::File { data, .. } => FormDataEntry::File { data, obj: None },
        text => text,
    })).collect()))
}

/// What `method=dialog` does in place of sending `form`: closes the dialog it is in, with the
/// submitter's value as the result. False for the other methods.
fn close_dialog(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>) -> JsResult<bool> {
    let found = with_host(cx, |_, h| {
        let dom = &h.page.dom;
        let method = submitter.and_then(|s| dom.get_attr(s, "formmethod")).or_else(|| dom.get_attr(form, "method"));
        if !method.is_some_and(|m| m.trim().eq_ignore_ascii_case("dialog")) { return Ok(None); }
        let dialog = dom.ancestors(form).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("dialog")));
        let result = submitter.and_then(|s| {
            let image = dom.element_data(s).is_some_and(|e| e.is_html("input") && input_type(e) == "image");
            if !image { return dom.get_attr(s, "value").map(str::to_owned); }
            let (x, y) = h.attrs.image_submit_coords.get(&s).copied().unwrap_or_default();
            Some(format!("{x},{y}"))
        });
        Ok(Some((dialog, result)))
    })?;
    let Some((dialog, result)) = found else { return Ok(false) };
    if let Some(dialog) = dialog {
        let target = with_host(cx, |vm, h| Ok(h.wrap_node(vm, dialog)))?;
        let value = result.map(|s| cx.vm.new_string(&s));
        crate::form_build::layer_action(cx, target, value.as_slice(), "close")?;
    }
    Ok(true)
}

/// Fires a cancelable `submit` at `form`: false when cancelled, or asked for by one of its listeners.
fn fire_submit(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>) -> JsResult<bool> {
    let Some((target, event)) = with_host(cx, |vm, h| {
        if !h.attrs.submitting.insert(form) { return Ok(None); }
        let target = h.wrap_node(vm, form);
        let submitter = submitter.map_or(JsValue::NULL, |s| h.wrap_node(vm, s));
        let (_, event) = h.new_event(vm, "SubmitEvent", LiveEvent::new("submit", true, true, JsValue::NULL));
        field(vm, event.as_obj().unwrap(), "submitter", submitter);
        Ok(Some((target, event)))
    })? else { return Ok(false) };
    cx.root(target);
    cx.root(event);
    let allowed = dispatch(cx, target, event);
    with_host(cx, |_, h| { h.attrs.submitting.remove(&form); Ok(()) })?;
    allowed
}

/// The encoding `form` is sent in.
pub(crate) fn submission_charset(h: &WebHost, form: NodeId) -> Charset {
    crate::charset::form_encoding(h.page.dom.get_attr(form, "accept-charset"), h.document_charset(h.owner_document(form)))
}

/// `entries` as the pairs an URL-encoded or plain text form sends: files by their names, line
/// ends as CRLF.
fn name_value_pairs(entries: &EntryList) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
    use makepad_web_net::form_data::normalize_crlf as crlf;
    entries.iter().map(|(name, entry)| (crlf(name), match entry {
        FormDataEntry::Text(text) => crlf(text),
        FormDataEntry::File { data, .. } => crlf(data.name.as_deref().unwrap_or("blob")),
    }))
}

/// `entries` as the query of a GET, or an `application/x-www-form-urlencoded` body.
pub(crate) fn urlencoded(entries: &EntryList, charset: Charset) -> String {
    let mut body = String::new();
    for (name, value) in name_value_pairs(entries) {
        crate::charset::append_urlencoded_pair(&mut body, &name, &value, charset);
    }
    body
}

/// The body and `Content-Type` of a POST of `entries` as `enctype`.
pub(crate) fn form_body(entries: &EntryList, enctype: &str, charset: Charset, random_bytes: fn(&mut [u8]) -> std::io::Result<()>) -> (Vec<u8>, String) {
    match enctype {
        "multipart/form-data" => {
            let mut entropy = [0u8; 16];
            let _ = random_bytes(&mut entropy);
            let Ok(body) = multipart(entries, entropy, |e| {
                eprintln!("multipart/form-data: a file part could not be read: {e}");
                Ok::<_, std::convert::Infallible>(())
            });
            body
        }
        "text/plain" => {
            let mut body = String::new();
            for (name, value) in name_value_pairs(entries) {
                body.push_str(&name);
                body.push('=');
                body.push_str(&value);
                body.push_str("\r\n");
            }
            (body.into_bytes(), "text/plain".into())
        }
        _ => (urlencoded(entries, charset).into_bytes(), "application/x-www-form-urlencoded".into()),
    }
}
