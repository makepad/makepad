use super::AndroidTarget;
use crate::utils::{get_linked_packages, is_plain_name, print_merge_summary};
use std::collections::{BTreeMap, BTreeSet};

/// The `[package.metadata]` table a crate declares its Android manifest entries in. Crates name the
/// components they need by role rather than makepad class, so other toolkits' build tools can read it.
const METADATA_TABLE: &str = "android-manifest";

/// The elements whose `android:name` is a class Android instantiates.
const COMPONENT_ELEMENTS: [&str; 6] = [
    "application",
    "activity",
    "service",
    "receiver",
    "provider",
    "instrumentation",
];

const PERMISSION_ELEMENTS: [&str; 2] = ["uses-permission", "uses-permission-sdk-23"];

/// A component this cargo-makepad ships, under the role a crate asks for it by.
pub struct ToolkitComponent {
    role: &'static str,
    element: &'static str,
    class: &'static str,
    /// Attributes besides the name and `android:exported="false"`, which every one of them gets.
    attributes: &'static str,
}

/// None of them has an intent filter, so only explicit intents from the app itself reach them.
static TOOLKIT_COMPONENTS: [ToolkitComponent; 4] = [
    ToolkitComponent {
        role: "intent-receiver",
        element: "receiver",
        class: "dev.makepad.android.MakepadReceiver",
        attributes: "",
    },
    ToolkitComponent {
        role: "intent-activity",
        element: "activity",
        class: "dev.makepad.android.MakepadIntentActivity",
        attributes: r#" android:noHistory="true" android:excludeFromRecents="true" android:theme="@android:style/Theme.NoDisplay""#,
    },
    ToolkitComponent {
        role: "keep-alive-service",
        element: "service",
        class: "dev.makepad.android.MakepadKeepAliveService",
        attributes: "",
    },
    ToolkitComponent {
        role: "job-service",
        element: "service",
        class: "dev.makepad.android.MakepadJobService",
        attributes: r#" android:permission="android.permission.BIND_JOB_SERVICE""#,
    },
];

/// One package's `[package.metadata.android-manifest]`.
pub struct ManifestRequest {
    package: String,
    uses_permissions: Vec<String>,
    toolkit_components: Vec<&'static ToolkitComponent>,
}

/// The `[package.metadata.android-manifest]` of every package the build links for any of
/// `android_targets`, since one manifest serves them all.
pub fn collect_manifest_requests(
    build_crate: &str,
    android_targets: &[AndroidTarget],
    cargo_args: &[String],
) -> Result<Vec<ManifestRequest>, String> {
    let targets: Vec<&str> = android_targets.iter().map(AndroidTarget::toolchain).collect();
    let mut requests = Vec::new();
    for package in get_linked_packages(build_crate, &targets, cargo_args)? {
        let Some([uses_permissions, roles]) = package
            .get_metadata_lists(METADATA_TABLE, ["uses-permissions", "toolkit-components"])?
        else {
            continue;
        };
        if let Some(permission) = uses_permissions.iter().find(|p| !is_plain_name(p)) {
            return Err(format!(
                "`{}` asks for the Android permission `{permission}`, which isn't a valid permission name",
                package.name
            ));
        }
        let toolkit_components = roles
            .iter()
            .map(|role| {
                TOOLKIT_COMPONENTS
                    .iter()
                    .find(|component| component.role == role)
                    .ok_or_else(|| {
                        let known: Vec<&str> =
                            TOOLKIT_COMPONENTS.iter().map(|component| component.role).collect();
                        format!(
                            "`{}` asks for the Android toolkit component `{role}`, which this cargo-makepad doesn't provide (known: {})",
                            package.name,
                            known.join(", ")
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !uses_permissions.is_empty() || !toolkit_components.is_empty() {
            requests.push(ManifestRequest {
                package: package.name,
                uses_permissions,
                toolkit_components,
            });
        }
    }
    Ok(requests)
}

/// Adds what `requests` ask for and `manifest` doesn't declare yet: permissions right before
/// `<application>`, components at its end, each block under a comment naming who asked for it.
pub fn merge_manifest_requests(
    manifest: &str,
    requests: &[ManifestRequest],
) -> Result<String, String> {
    if requests.is_empty() {
        return Ok(manifest.to_string());
    }
    let tags = scan_tags(manifest);
    let declares = |elements: &[&str], name: &str| {
        tags.iter().any(|tag| {
            !tag.is_end
                && elements.contains(&tag.name)
                && tag.get_attribute("android:name") == Some(name)
        })
    };

    let mut permissions = BTreeMap::<&str, BTreeSet<&str>>::new();
    for request in requests {
        for permission in &request.uses_permissions {
            if !declares(&PERMISSION_ELEMENTS, permission) {
                permissions.entry(permission.as_str()).or_default().insert(request.package.as_str());
            }
        }
    }
    let mut components = Vec::new();
    for component in &TOOLKIT_COMPONENTS {
        let packages: BTreeSet<&str> = requests
            .iter()
            .filter(|request| request.toolkit_components.iter().any(|c| c.role == component.role))
            .map(|request| request.package.as_str())
            .collect();
        if !packages.is_empty() && !declares(&COMPONENT_ELEMENTS, component.class) {
            components.push((component, packages));
        }
    }

    let asking: BTreeSet<&str> = requests.iter().map(|request| request.package.as_str()).collect();
    let added = [(permissions.len(), "permission"), (components.len(), "component")];
    if permissions.is_empty() && components.is_empty() {
        print_merge_summary("Android manifest", &added, &BTreeSet::new(), &asking);
        return Ok(manifest.to_string());
    }
    let Some(application) = tags.iter().find(|tag| tag.name == "application" && !tag.is_end) else {
        return Err(format!(
            "the Android manifest has no <application>, so cargo-makepad can't add the entries from {}",
            asking.iter().copied().collect::<Vec<_>>().join(", ")
        ));
    };

    // Components go in after the permissions' spot, so adding them first keeps that offset valid.
    let mut merged = manifest.to_string();
    let mut added_for = BTreeSet::new();
    if !components.is_empty() {
        let packages: BTreeSet<&str> =
            components.iter().flat_map(|(_, packages)| packages.iter().copied()).collect();
        let mut lines = vec![build_added_by_comment(&packages)];
        lines.extend(components.iter().map(|(component, _)| {
            format!(
                r#"<{} android:name="{}" android:exported="false"{} />"#,
                component.element, component.class, component.attributes
            )
        }));
        added_for.extend(packages);
        if application.is_empty {
            // `<application ... />` has nowhere to put children, so it turns into a start and end tag.
            let indent = get_indent_before(manifest, application.start).unwrap_or("");
            let mut element = String::from(">\n");
            for line in &lines {
                element.push_str(&format!("{indent}    {line}\n"));
            }
            element.push_str(&format!("{indent}</application>"));
            let attributes_end = manifest[..application.end - 2].trim_end().len();
            merged.replace_range(attributes_end..application.end, &element);
        } else {
            let Some(end) = tags.iter().rev().find(|tag| tag.name == "application" && tag.is_end)
            else {
                return Err("the Android manifest's <application> is never closed".to_string());
            };
            // One level deeper than `</application>`, as deep as the line above it if that's deeper.
            let nesting = get_indent_before(manifest, end.start).map_or("", |indent| {
                let line_start = end.start - indent.len();
                manifest[..line_start]
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .map(|line| &line[..line.len() - line.trim_start().len()])
                    .and_then(|above| above.strip_prefix(indent))
                    .filter(|deeper| !deeper.is_empty())
                    .unwrap_or("    ")
            });
            insert_lines(&mut merged, end.start, nesting, &lines);
        }
    }
    if !permissions.is_empty() {
        let packages: BTreeSet<&str> = permissions.values().flatten().copied().collect();
        let mut lines = vec![build_added_by_comment(&packages)];
        lines.extend(
            permissions
                .keys()
                .map(|permission| format!(r#"<uses-permission android:name="{permission}" />"#)),
        );
        added_for.extend(packages);
        insert_lines(&mut merged, application.start, "", &lines);
    }

    print_merge_summary("Android manifest", &added, &added_for, &asking);
    Ok(merged)
}

/// Fails when `manifest` names a class in makepad's Java package that isn't in `shipped_classes`.
pub fn check_makepad_classes(manifest: &str, shipped_classes: &[&str]) -> Result<(), String> {
    for tag in scan_tags(manifest) {
        if tag.is_end || !COMPONENT_ELEMENTS.contains(&tag.name) {
            continue;
        }
        let Some(class) = tag
            .get_attribute("android:name")
            .and_then(|name| name.strip_prefix("dev.makepad.android."))
        else {
            continue;
        };
        // A nested class ships in its outer class's file.
        let outer_class = class.split('$').next().unwrap_or(class);
        if !shipped_classes.contains(&outer_class) {
            return Err(format!(
                "the Android manifest names dev.makepad.android.{class}, which this cargo-makepad doesn't ship; build with the cargo-makepad from the makepad revision the app depends on"
            ));
        }
    }
    Ok(())
}

fn build_added_by_comment(packages: &BTreeSet<&str>) -> String {
    let packages = packages.iter().copied().collect::<Vec<_>>().join(", ");
    // An XML comment can't hold `--`.
    format!("<!-- Added by cargo-makepad for {} -->", packages.replace("--", "- "))
}

/// The whitespace its line has before `pos`, or `None` if other text comes first.
fn get_indent_before(text: &str, pos: usize) -> Option<&str> {
    let line_start = text[..pos].rfind('\n').map_or(0, |newline| newline + 1);
    let indent = &text[line_start..pos];
    indent.chars().all(char::is_whitespace).then_some(indent)
}

/// Inserts `lines` before `pos`, each on its own line, indented like `pos`'s line plus `nesting`.
fn insert_lines(text: &mut String, pos: usize, nesting: &str, lines: &[String]) {
    let (indent, mut block) = match get_indent_before(text, pos) {
        Some(indent) => (indent.to_string(), String::new()),
        None => (String::new(), String::from("\n")),
    };
    for line in lines {
        block.push_str(&format!("{nesting}{line}\n{indent}"));
    }
    text.insert_str(pos, &block);
}

/// A start or end tag of an XML document.
struct Tag<'a> {
    name: &'a str,
    /// The byte offsets of its `<` and of what follows its `>`.
    start: usize,
    end: usize,
    is_end: bool,
    /// `<name ... />`, which has no end tag.
    is_empty: bool,
    attributes: Vec<(&'a str, &'a str)>,
}

impl<'a> Tag<'a> {
    fn get_attribute(&self, name: &str) -> Option<&'a str> {
        self.attributes.iter().find(|(key, _)| *key == name).map(|(_, value)| *value)
    }
}

/// Every start and end tag in `xml`, skipping comments, CDATA, declarations and processing
/// instructions. It's lenient with malformed markup, since aapt reports that far better.
fn scan_tags(xml: &str) -> Vec<Tag<'_>> {
    let bytes = xml.as_bytes();
    let skip_whitespace = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    let mut tags = Vec::new();
    let mut pos = 0;
    while let Some(offset) = xml[pos..].find('<') {
        let start = pos + offset;
        let rest = &xml[start..];
        let skipped = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>"), ("<!", ">")]
            .into_iter()
            .find(|(open, _)| rest.starts_with(open));
        if let Some((open, close)) = skipped {
            let Some(close_offset) = rest[open.len()..].find(close) else {
                break;
            };
            pos = start + open.len() + close_offset + close.len();
            continue;
        }

        let is_end = rest.starts_with("</");
        let mut i = start + if is_end { 2 } else { 1 };
        let name_start = i;
        while bytes.get(i).is_some_and(|&b| !b.is_ascii_whitespace() && b != b'/' && b != b'>') {
            i += 1;
        }
        let name = &xml[name_start..i];
        let mut attributes = Vec::new();
        let mut is_empty = false;
        loop {
            i = skip_whitespace(i);
            match bytes.get(i) {
                None => return tags,
                Some(b'>') => {
                    i += 1;
                    break;
                }
                Some(b'/') if bytes.get(i + 1) == Some(&b'>') => {
                    is_empty = true;
                    i += 2;
                    break;
                }
                _ => {}
            }
            let key_start = i;
            while bytes
                .get(i)
                .is_some_and(|&b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'/' | b'>'))
            {
                i += 1;
            }
            let key = &xml[key_start..i];
            i = skip_whitespace(i);
            if key.is_empty() || bytes.get(i) != Some(&b'=') {
                // Not an attribute; step over a stray byte so the scan keeps moving.
                i += usize::from(key.is_empty());
                continue;
            }
            i = skip_whitespace(i + 1);
            let Some(&quote) = bytes.get(i).filter(|&&b| b == b'"' || b == b'\'') else {
                continue;
            };
            let value_start = i + 1;
            let Some(value_len) = xml[value_start..].find(char::from(quote)) else {
                return tags;
            };
            attributes.push((key, &xml[value_start..value_start + value_len]));
            i = value_start + value_len + 1;
        }
        tags.push(Tag {
            name,
            start,
            end: i,
            is_end,
            is_empty,
            attributes,
        });
        pos = i;
    }
    tags
}
