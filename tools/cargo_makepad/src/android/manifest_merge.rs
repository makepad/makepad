use super::AndroidTarget;
use crate::utils::{get_linked_packages, is_plain_name, print_merge_summary};
use std::collections::{BTreeMap, BTreeSet};

/// The `[package.metadata]` table a crate declares its Android manifest entries in. Crates name the
/// components they need by role rather than makepad class, so other toolkits' build tools can read it.
const METADATA_TABLE: &str = "android-manifest";

/// The keys of `METADATA_TABLE`, each a list of strings.
const METADATA_KEYS: [&str; 8] = [
    "uses-permissions",
    "toolkit-components",
    "exported-receiver-actions",
    "bind-service-actions",
    "query-intent-actions",
    "query-packages",
    "deep-links",
    "app-links",
];

/// The elements whose `android:name` is a class Android instantiates.
const COMPONENT_ELEMENTS: [&str; 6] = [
    "application",
    "activity",
    "service",
    "receiver",
    "provider",
    "instrumentation",
];

/// A component this cargo-makepad ships, under the role a crate asks for it by.
struct ToolkitComponent {
    role: &'static str,
    element: &'static str,
    class: &'static str,
    is_exported: bool,
    /// Attributes besides the name and `android:exported`.
    attributes: &'static str,
    /// The actions its intent filter always has.
    actions: &'static [&'static str],
    /// The key of `METADATA_TABLE` that crates list more of its actions under.
    actions_key: Option<&'static str>,
}

/// The unexported ones have no intent filter, so only explicit intents from the app itself reach
/// them. The exported ones are for other apps, and the receivers take only their filter's actions.
static TOOLKIT_COMPONENTS: [ToolkitComponent; 7] = [
    ToolkitComponent {
        role: "intent-receiver",
        element: "receiver",
        class: "dev.makepad.android.MakepadReceiver",
        is_exported: false,
        attributes: "",
        actions: &[],
        actions_key: None,
    },
    ToolkitComponent {
        role: "intent-activity",
        element: "activity",
        class: "dev.makepad.android.MakepadIntentActivity",
        is_exported: false,
        attributes: r#" android:noHistory="true" android:excludeFromRecents="true" android:theme="@android:style/Theme.NoDisplay""#,
        actions: &[],
        actions_key: None,
    },
    ToolkitComponent {
        role: "keep-alive-service",
        element: "service",
        class: "dev.makepad.android.MakepadKeepAliveService",
        is_exported: false,
        attributes: "",
        actions: &[],
        actions_key: None,
    },
    ToolkitComponent {
        role: "job-service",
        element: "service",
        class: "dev.makepad.android.MakepadJobService",
        is_exported: false,
        attributes: r#" android:permission="android.permission.BIND_JOB_SERVICE""#,
        actions: &[],
        actions_key: None,
    },
    ToolkitComponent {
        role: "exported-intent-receiver",
        element: "receiver",
        class: "dev.makepad.android.MakepadExportedReceiver",
        is_exported: true,
        attributes: "",
        actions: &[],
        actions_key: Some("exported-receiver-actions"),
    },
    ToolkitComponent {
        role: "cloud-messaging-receiver",
        element: "receiver",
        class: "dev.makepad.android.MakepadCloudMessagingReceiver",
        is_exported: true,
        // Only Google Play services holds this permission.
        attributes: r#" android:permission="com.google.android.c2dm.permission.SEND""#,
        actions: &[
            "com.google.android.c2dm.intent.RECEIVE",
            "com.google.android.c2dm.intent.REGISTRATION",
        ],
        actions_key: None,
    },
    ToolkitComponent {
        role: "bind-service",
        element: "service",
        class: "dev.makepad.android.MakepadBindService",
        is_exported: true,
        attributes: "",
        actions: &[],
        actions_key: Some("bind-service-actions"),
    },
];

/// URLs that the app's main activity takes `ACTION_VIEW` intents for. Each gets an intent filter of
/// its own, since one filter's `<data>` elements combine into more URLs than were asked for.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Link {
    /// The attributes of its `<data>`: a scheme, then a host and a path prefix if it has them.
    data: Vec<(&'static str, String)>,
    /// Whether Android checks the host's `assetlinks.json`, so the user needn't allow the link.
    is_verified: bool,
}

impl Link {
    /// Parses a pattern like `myapp:`, `https://example.org` or `https://*.example.org/share`.
    fn parse(pattern: &str, is_verified: bool) -> Result<Self, &'static str> {
        let (scheme, rest) = pattern
            .split_once(':')
            .ok_or("has no scheme, like `myapp:` or `https://example.org`")?;
        if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return Err("has an invalid scheme");
        }
        // Android matches schemes and hosts in lowercase only.
        let scheme = scheme.to_ascii_lowercase();
        let is_web = matches!(scheme.as_str(), "http" | "https");
        let mut data = vec![("android:scheme", scheme)];
        if let Some(rest) = rest.strip_prefix("//") {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let is_host = host.strip_prefix("*.").unwrap_or(host).split('.').all(|label| {
                !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            });
            if !is_host {
                return Err("needs a plain host after its `//`, with no port or user");
            }
            data.push(("android:host", host.to_ascii_lowercase()));
            if path.contains(|c: char| !c.is_ascii_graphic() || "\"'<>&?#*".contains(c)) {
                return Err("has characters in its path that a path prefix can't have");
            }
            if path.len() > 1 {
                data.push(("android:pathPrefix", path.to_string()));
            }
        } else if !rest.is_empty() {
            return Err("has more than a scheme, but no `//` before its host");
        } else if is_web {
            return Err("would take every web link, so it needs a host");
        }
        if is_verified && !is_web {
            return Err("isn't a web address, so it belongs under `deep-links`");
        }
        Ok(Self { data, is_verified })
    }
}

/// One package's `[package.metadata.android-manifest]`.
pub struct ManifestRequest {
    package: String,
    /// What it lists under each of `METADATA_KEYS`.
    lists: BTreeMap<&'static str, Vec<String>>,
    /// Its `deep-links` and `app-links`, parsed.
    links: Vec<Link>,
}

impl ManifestRequest {
    fn is_asking_for(&self, component: &ToolkitComponent) -> bool {
        self.lists["toolkit-components"].iter().any(|role| role == component.role)
    }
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
        let Some(lists) = package.get_metadata_lists(METADATA_TABLE, METADATA_KEYS)? else {
            continue;
        };
        let lists: BTreeMap<&'static str, Vec<String>> = METADATA_KEYS.into_iter().zip(lists).collect();
        let mut links = Vec::new();
        for (&key, entries) in &lists {
            for entry in entries {
                let result = match key {
                    "toolkit-components" if TOOLKIT_COMPONENTS.iter().any(|c| c.role == entry) => Ok(()),
                    "toolkit-components" => {
                        Err("this cargo-makepad doesn't provide (see `cargo makepad android help`)")
                    }
                    "deep-links" | "app-links" => {
                        Link::parse(entry, key == "app-links").map(|link| links.push(link))
                    }
                    _ if is_plain_name(entry) => Ok(()),
                    _ => Err("isn't a valid name"),
                };
                result.map_err(|problem| {
                    format!(
                        "`{}`'s [package.metadata.{METADATA_TABLE}] lists `{entry}` under `{key}`, which {problem}",
                        package.name
                    )
                })?;
            }
        }
        requests.push(ManifestRequest { package: package.name, lists, links });
    }
    for component in &TOOLKIT_COMPONENTS {
        let Some(key) = component.actions_key else {
            continue;
        };
        let asking = requests.iter().find(|request| request.is_asking_for(component));
        let listing = requests.iter().find(|request| !request.lists[key].is_empty());
        match (asking, listing) {
            (Some(request), None) => {
                return Err(format!(
                    "`{}` asks for the Android toolkit component `{}`, but no crate lists the actions it takes under `{key}`",
                    request.package, component.role
                ));
            }
            (None, Some(request)) => {
                return Err(format!(
                    "`{}` lists `{key}`, but no crate asks for the Android toolkit component `{}`, which takes them",
                    request.package, component.role
                ));
            }
            _ => {}
        }
    }
    Ok(requests)
}

/// Adds what `requests` ask for and `manifest` doesn't declare yet, each group of entries under a
/// comment that names the packages it's for.
pub fn merge_manifest_requests(
    manifest: &str,
    requests: &[ManifestRequest],
) -> Result<String, String> {
    if requests.is_empty() {
        return Ok(manifest.to_string());
    }
    let asking: BTreeSet<&str> = requests.iter().map(|request| request.package.as_str()).collect();
    let join = |packages: &BTreeSet<&str>| packages.iter().copied().collect::<Vec<_>>().join(", ");
    let fail = |problem: &str| {
        format!("cargo-makepad can't add the entries for {} to the Android manifest: {problem}", join(&asking))
    };
    let Some(document) = parse_xml(manifest) else {
        return Ok(manifest.to_string());
    };
    let root = document.get_children("manifest").next().unwrap_or(&document);
    let application =
        root.get_children("application").next().ok_or_else(|| fail("it has no <application>"))?;
    let application_end =
        application.end.ok_or_else(|| fail("its <application> has no end tag"))?;
    let main_activity = application.get_children("activity").find(|activity| {
        activity
            .get_children("intent-filter")
            .any(|filter| filter.has_child("action", "android.intent.action.MAIN"))
    });

    let mut merged = manifest.to_string();
    let mut added_for = BTreeSet::new();
    // The groups go in from the manifest's end to its start, so every `pos` stays valid.
    let mut insert = |pos: usize, nesting: &str, packages: BTreeSet<_>, lines: &str| {
        let line_start = manifest[..pos].rfind('\n').map_or(0, |newline| newline + 1);
        let before = &manifest[line_start..pos];
        let indent = &before[..before.len() - before.trim_start().len()];
        // An XML comment can't hold `--`.
        let comment = format!("<!-- Added by cargo-makepad for {} -->", join(&packages).replace("--", "- "));
        let block: String = std::iter::once(comment.as_str())
            .chain(lines.lines())
            .map(|line| format!("{nesting}{line}\n{indent}"))
            .collect();
        merged.insert_str(pos, &block);
        added_for.extend(packages);
    };

    let mut component_count = 0;
    let mut component_packages = BTreeSet::new();
    let mut lines = String::new();
    for component in &TOOLKIT_COMPONENTS {
        let mut actions: BTreeSet<&str> = component.actions.iter().copied().collect();
        let mut packages = BTreeSet::new();
        for request in requests {
            let listed = component.actions_key.map_or(&[][..], |key| &request.lists[key][..]);
            if request.is_asking_for(component) || !listed.is_empty() {
                packages.insert(request.package.as_str());
                actions.extend(listed.iter().map(String::as_str));
            }
        }
        if packages.is_empty() {
            continue;
        }
        let declared = application
            .children
            .iter()
            .find(|child| child.get_attribute("android:name") == Some(component.class));
        if let Some(declared) = declared {
            // The app's own declaration wins, but crates rely on the actions they asked for.
            actions.retain(|action| {
                !declared.get_children("intent-filter").any(|filter| filter.has_child("action", action))
            });
            if !actions.is_empty() {
                eprintln!(
                    "warning: the Android manifest declares {} itself, so cargo-makepad doesn't add the actions {} for {}",
                    component.class,
                    join(&actions),
                    join(&packages)
                );
            }
            continue;
        }
        component_count += 1;
        component_packages.extend(packages);
        let start_tag = format!(
            r#"<{} android:name="{}" android:exported="{}"{}"#,
            component.element, component.class, component.is_exported, component.attributes
        );
        if actions.is_empty() {
            lines.push_str(&format!("{start_tag} />\n"));
            continue;
        }
        let actions: String =
            actions.iter().map(|action| format!("        <action android:name=\"{action}\" />\n")).collect();
        lines.push_str(&format!(
            "{start_tag}>\n    <intent-filter>\n{actions}    </intent-filter>\n</{}>\n",
            component.element
        ));
    }
    if component_count > 0 {
        insert(application_end, "    ", component_packages, &lines);
    }

    let links = find_missing(requests, |request| &request.links, |link| {
        main_activity.is_some_and(|activity| {
            activity.get_children("intent-filter").any(|filter| {
                filter.has_child("action", "android.intent.action.VIEW")
                    && filter.get_children("data").any(|data| {
                        data.attributes.len() == link.data.len()
                            && link.data.iter().all(|(key, value)| data.get_attribute(key) == Some(value))
                    })
            })
        })
    });
    if !links.is_empty() {
        let activity_end = main_activity
            .and_then(|activity| activity.end)
            .ok_or_else(|| fail("it has no activity that the launcher starts, which the deep links go in"))?;
        let mut lines = String::new();
        for link in links.keys() {
            let auto_verify = if link.is_verified { r#" android:autoVerify="true""# } else { "" };
            let data: String =
                link.data.iter().map(|(key, value)| format!(r#" {key}="{value}""#)).collect();
            lines.push_str(&format!(
                r#"<intent-filter{auto_verify}>
    <action android:name="android.intent.action.VIEW" />
    <category android:name="android.intent.category.DEFAULT" />
    <category android:name="android.intent.category.BROWSABLE" />
    <data{data} />
</intent-filter>
"#
            ));
        }
        insert(activity_end, "    ", links.values().flatten().copied().collect(), &lines);
    }

    let query_actions = find_missing(requests, |request| &request.lists["query-intent-actions"], |action| {
        // An `<intent>` with more than an action makes fewer apps visible.
        root.get_children("queries").flat_map(|queries| queries.get_children("intent")).any(|intent| {
            intent.children.len() == 1 && intent.has_child("action", action)
        })
    });
    let query_packages = find_missing(requests, |request| &request.lists["query-packages"], |name| {
        root.get_children("queries").any(|queries| queries.has_child("package", name))
    });
    if !query_actions.is_empty() || !query_packages.is_empty() {
        let mut lines = String::from("<queries>\n");
        for action in query_actions.keys() {
            lines.push_str(&format!("    <intent>\n        <action android:name=\"{action}\" />\n    </intent>\n"));
        }
        for name in query_packages.keys() {
            lines.push_str(&format!("    <package android:name=\"{name}\" />\n"));
        }
        lines.push_str("</queries>");
        let packages = query_actions.values().chain(query_packages.values()).flatten().copied().collect();
        insert(application.start, "", packages, &lines);
    }

    let permissions = find_missing(requests, |request| &request.lists["uses-permissions"], |name| {
        root.has_child("uses-permission", name) || root.has_child("uses-permission-sdk-23", name)
    });
    if !permissions.is_empty() {
        let lines: String =
            permissions.keys().map(|name| format!("<uses-permission android:name=\"{name}\" />\n")).collect();
        insert(application.start, "", permissions.values().flatten().copied().collect(), &lines);
    }

    let added = [
        (permissions.len(), "permission"),
        (component_count, "component"),
        (links.len(), "deep link"),
        (query_actions.len(), "queried intent"),
        (query_packages.len(), "queried package"),
    ];
    print_merge_summary("Android manifest", &added, &added_for, &asking);
    Ok(merged)
}

/// The entries `requests` have in `get_entries` that aren't declared yet, each with the packages
/// that ask for it.
fn find_missing<T: Ord>(
    requests: &[ManifestRequest],
    get_entries: fn(&ManifestRequest) -> &Vec<T>,
    is_declared: impl Fn(&T) -> bool,
) -> BTreeMap<&T, BTreeSet<&str>> {
    let mut missing = BTreeMap::<&T, BTreeSet<&str>>::new();
    for request in requests {
        for entry in get_entries(request) {
            if !is_declared(entry) {
                missing.entry(entry).or_default().insert(&request.package);
            }
        }
    }
    missing
}

/// Fails when `manifest` names a class in makepad's Java package that isn't in `shipped_classes`.
pub fn check_makepad_classes(manifest: &str, shipped_classes: &[&str]) -> Result<(), String> {
    let mut elements: Vec<_> = parse_xml(manifest).into_iter().collect();
    while let Some(element) = elements.pop() {
        let class = element
            .get_attribute("android:name")
            .and_then(|name| name.strip_prefix("dev.makepad.android."))
            .filter(|_| COMPONENT_ELEMENTS.contains(&element.name));
        if let Some(class) = class.filter(|class| !shipped_classes.contains(class)) {
            return Err(format!(
                "the Android manifest names dev.makepad.android.{class}, which this cargo-makepad doesn't ship; build with the cargo-makepad from the makepad revision the app depends on"
            ));
        }
        elements.extend(element.children);
    }
    Ok(())
}

/// An element of an XML document.
#[derive(Default)]
struct Element<'a> {
    name: &'a str,
    attributes: Vec<(&'a str, &'a str)>,
    children: Vec<Element<'a>>,
    /// The byte offset of its start tag.
    start: usize,
    /// The byte offset of its end tag, if it has one.
    end: Option<usize>,
}

impl<'a> Element<'a> {
    fn get_attribute(&self, name: &str) -> Option<&'a str> {
        self.attributes.iter().find(|(key, _)| *key == name).map(|(_, value)| *value)
    }

    fn get_children<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'b Element<'a>> {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// Whether it has a child `element` with this `android:name`.
    fn has_child(&self, element: &str, name: &str) -> bool {
        self.get_children(element).any(|child| child.get_attribute("android:name") == Some(name))
    }
}

/// Parses `xml` into a nameless element that holds the root one. It skips comments, CDATA and
/// declarations, and returns `None` if the tags don't match, since aapt reports that far better.
fn parse_xml(xml: &str) -> Option<Element<'_>> {
    // The elements we're inside of.
    let mut open = vec![Element::default()];
    let mut pos = 0;
    while let Some(offset) = xml[pos..].find('<') {
        let start = pos + offset;
        let rest = &xml[start..];
        let skipped = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>"), ("<!", ">")]
            .into_iter()
            .find(|(opening, _)| rest.starts_with(opening));
        if let Some((opening, closing)) = skipped {
            let len = rest[opening.len()..].find(closing)?;
            pos = start + opening.len() + len + closing.len();
            continue;
        }

        let mut quote = None;
        let tag_len = rest.find(|c| {
            match quote {
                Some(opening) if opening == c => quote = None,
                None if matches!(c, '"' | '\'') => quote = Some(c),
                _ => {}
            }
            quote.is_none() && c == '>'
        })?;
        pos = start + tag_len + 1;
        let tag = &rest[1..tag_len];
        if let Some(name) = tag.strip_prefix('/') {
            let mut closed = open.pop().filter(|element| element.name == name.trim_end())?;
            closed.end = Some(start);
            open.last_mut()?.children.push(closed);
            continue;
        }

        let (tag, is_empty) = match tag.strip_suffix('/') {
            Some(tag) => (tag, true),
            None => (tag, false),
        };
        let (name, mut attributes) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        let mut element = Element { name, start, ..Element::default() };
        while let Some((key, value)) = attributes.split_once('=') {
            let value = value.trim_start();
            let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
                break;
            };
            let Some((value, after)) = value[1..].split_once(quote) else {
                break;
            };
            element.attributes.push((key.trim(), value));
            attributes = after;
        }
        if is_empty {
            open.last_mut()?.children.push(element);
        } else {
            open.push(element);
        }
    }
    open.pop().filter(|_| open.is_empty())
}
