//! The entitlements that an app and its extensions are signed with.

use super::compile::ProvisionData;
use super::info_plist::{read_dictionary, BundleSettings};
use super::plist::Plist;
use crate::makepad_network::digest::sha256_hash;
use crate::makepad_shell::write_text;
use crate::utils::run_command;
use std::path::Path;
use std::process::Command;

/// Load the optional entitlements file of an app or extension.
pub(super) fn load(settings: &BundleSettings) -> Result<Option<Plist>, String> {
    let Some(path) = settings.get_path("entitlements")? else {
        return Ok(None);
    };
    let xml = read_dictionary(&path)
        .map_err(|e| format!("Cannot read entitlements {}: {e}", path.display()))?;
    if xml.contains("$(") {
        return Err(format!(
            "{} uses an Xcode build setting like $(AppIdentifierPrefix), write out its value instead",
            path.display()
        ));
    }
    Plist::parse(&xml)
        .map(Some)
        .ok_or_else(|| format!("Cannot parse entitlements {}", path.display()))
}

/// The rustc arguments that embed `entitlements` in a simulator binary, which is where the
/// simulator reads them.
pub(super) fn make_simulator_link_args(entitlements: &Plist, dir: &Path) -> Result<Vec<String>, String> {
    let contents = entitlements.to_xml();
    // Named after the contents, so that changing them makes cargo link again.
    let name: String = sha256_hash(contents.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
    let xml = dir.join(format!("{name}.xcent"));
    let der = dir.join(format!("{name}.xcent.der"));
    write_text(&xml, &contents)?;
    run_command(Command::new("/usr/bin/derq")
        .args(["query", "-f", "xml", "--raw", "-i"])
        .arg(&xml)
        .arg("-o")
        .arg(&der))?;
    let mut args = Vec::new();
    for (section, path) in [("__entitlements", &xml), ("__ents_der", &der)] {
        for arg in ["-sectcreate", "__TEXT", section, &path.to_string_lossy()] {
            args.extend(["-C".to_string(), format!("link-arg={arg}")]);
        }
    }
    Ok(args)
}

/// What to sign `bundle_id` with on a device: the entitlements that every app needs, and the
/// `requested` ones, which `profile` has to grant.
pub(super) fn resolve_for_device(
    bundle_id: &str,
    requested: Option<&Plist>,
    profile: &ProvisionData,
) -> Result<Plist, String> {
    let app_id = format!("{}.{bundle_id}", profile.team_ident);
    if !profile.is_for_bundle(bundle_id) {
        return Err(format!(
            "The provisioning profile \"{}\" ({}) is for {}, not {app_id}",
            profile.name, profile.uuid, profile.app_identifier
        ));
    }
    let can_debug = |entitlements: &Plist| entitlements.get("get-task-allow") != Some(&Plist::Bool(false));
    let mut signed = vec![
        ("application-identifier".to_string(), Plist::String(app_id)),
        ("com.apple.developer.team-identifier".to_string(), Plist::String(profile.team_ident.clone())),
        (
            "get-task-allow".to_string(),
            Plist::Bool(can_debug(&profile.entitlements) && requested.is_none_or(can_debug)),
        ),
    ];
    let mut missing = String::new();
    for (key, wanted) in requested.map(Plist::entries).unwrap_or_default() {
        if *wanted == Plist::Bool(false) || signed.iter().any(|(base, _)| base == key) {
            continue;
        }
        match profile.entitlements.get(key) {
            // Whether pushes come from Apple's development or production server is up to the profile.
            Some(grant) if key == "aps-environment" => signed.push((key.clone(), grant.clone())),
            Some(grant) if is_granted_by(wanted, grant) => signed.push((key.clone(), wanted.clone())),
            Some(grant) => missing.push_str(&format!("  {key} = {wanted} (only {grant})\n")),
            None => missing.push_str(&format!("  {key} = {wanted}\n")),
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "The provisioning profile \"{}\" ({}) doesn't grant these entitlements to {bundle_id}:\n{missing}\
             Enable their capabilities for this App ID in the Apple Developer portal, then download the new profile.",
            profile.name, profile.uuid
        ));
    }
    Ok(Plist::Dict(signed))
}

/// Whether what a profile grants includes all of `wanted`.
fn is_granted_by(wanted: &Plist, grant: &Plist) -> bool {
    match (wanted, grant) {
        (Plist::Array(wanted), _) => wanted.iter().all(|item| is_granted_by(item, grant)),
        (_, Plist::Array(grants)) => grants.iter().any(|grant| is_granted_by(wanted, grant)),
        (Plist::String(wanted), Plist::String(grant)) => is_match(grant, wanted),
        _ => wanted == grant,
    }
}

/// Whether `pattern`, which may end in a `*`, matches `value`.
pub(super) fn is_match(pattern: &str, value: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => value.starts_with(prefix),
        None => pattern == value,
    }
}
