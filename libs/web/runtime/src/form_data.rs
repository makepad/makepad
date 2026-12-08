//! Decode Fetch Body.formData() on Request and Response via `makepad_web_net`.
use crate::blob_js::{BlobData, FormDataEntry, FormDataState};
use crate::js_host::{HostClass, WebHost};
use makepad_js::{error::JsResult, vm::Vm, JsValue};
use makepad_web_net::{parse_form_data, FormDataValue, MimeType};

/// WHATWG Fetch §2.2.4 "get, decode, and split" + §2.2.5 "extract a MIME type".
pub(crate) fn extract_mime_type(headers: &Vec<(String, String)>) -> String {
    MimeType::extract_from_headers(headers)
        .map(|m| m.serialize())
        .unwrap_or_default()
}

pub(crate) fn decode(vm: &mut Vm, h: &mut WebHost, mime: &str, bytes: &[u8]) -> JsResult<JsValue> {
    vm.check_alloc(bytes.len())?;
    let parsed = parse_form_data(mime, bytes).map_err(|msg| vm.type_error(msg))?;
    let entries = parsed
        .into_iter()
        .map(|entry| {
            let value = match entry.value {
                FormDataValue::Text(s) => FormDataEntry::Text(s),
                FormDataValue::File {
                    filename,
                    content_type,
                    bytes,
                } => {
                    let mut file = BlobData::new(bytes, &content_type);
                    file.name = Some(filename);
                    FormDataEntry::File {
                        data: file,
                        obj: None,
                    }
                }
            };
            (entry.name, value)
        })
        .collect();
    let id = h.fresh_id();
    h.host_form_data.insert(id, FormDataState { entries });
    Ok(h.alloc(vm, HostClass::FormData, id, vec![]))
}
