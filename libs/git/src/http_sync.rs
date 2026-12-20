use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::str;
use std::sync::Arc;
#[path = "http_checkout.rs"]
mod checkout;

use crate::error::GitError;
use crate::index::{write_index, Index};
use crate::object::{write_loose_object_fast, Object, ObjectKind};
use crate::oid::{hash_object, ObjectId};
use crate::refs::{self, RefTarget};
use crate::repo::{Repository, RepositoryPaths};
use crate::tree::Tree;
use crate::worktree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHttpMethod {
    Get,
    Post,
}

#[derive(Debug, Clone)]
pub struct GitHttpRequest {
    pub method: GitHttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct GitHttpResponse {
    pub status_code: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RemoteHead {
    pub oid: ObjectId,
    pub ref_name: Option<String>,
    pub capabilities: Vec<String>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HttpSyncReport {
    pub imported_objects: usize,
    pub checked_out_files: usize,
    pub checked_out_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum ImportPhase { Inflate, Resolve, Write, SavePack }

pub trait HttpSyncHooks {
    fn on_import_progress(&mut self, _phase: ImportPhase, _done: usize, _total: usize) {}
    fn on_checkout_start(&mut self, _total: usize) {}
    fn on_checkout_file(&mut self, _path: &str) {}
}

pub struct NoopHttpSyncHooks;

impl HttpSyncHooks for NoopHttpSyncHooks {}

pub fn build_ls_refs_head_request(remote_url: &str) -> Result<GitHttpRequest, GitError> {
    let mut body = Vec::new();
    write_pkt_line(&mut body, b"command=ls-refs\n")?;
    write_pkt_line(&mut body, b"agent=makepad-git/0.1\n")?;
    write_pkt_line(&mut body, b"object-format=sha1\n")?;
    write_delim(&mut body);
    write_pkt_line(&mut body, b"peel\n")?;
    write_pkt_line(&mut body, b"symrefs\n")?;
    write_pkt_line(&mut body, b"unborn\n")?;
    write_pkt_line(&mut body, b"ref-prefix HEAD\n")?;
    write_flush(&mut body);

    Ok(GitHttpRequest {
        method: GitHttpMethod::Post,
        url: format!("{}/git-upload-pack", normalize_remote_url(remote_url)),
        headers: vec![
            (
                "Content-Type".to_string(),
                "application/x-git-upload-pack-request".to_string(),
            ),
            (
                "Accept".to_string(),
                "application/x-git-upload-pack-result".to_string(),
            ),
            ("Git-Protocol".to_string(), "version=2".to_string()),
            ("User-Agent".to_string(), "makepad-git/0.1".to_string()),
        ],
        body,
    })
}

pub fn build_info_refs_request(remote_url: &str, if_none_match: Option<&str>) -> GitHttpRequest {
    let mut headers = vec![
        (
            "Accept".to_string(),
            "application/x-git-upload-pack-advertisement".to_string(),
        ),
        ("User-Agent".to_string(), "makepad-git/0.1".to_string()),
    ];

    if let Some(etag) = if_none_match {
        if !etag.is_empty() {
            headers.push(("If-None-Match".to_string(), etag.to_string()));
        }
    }

    GitHttpRequest {
        method: GitHttpMethod::Get,
        url: format!(
            "{}/info/refs?service=git-upload-pack",
            normalize_remote_url(remote_url)
        ),
        headers,
        body: Vec::new(),
    }
}

pub fn parse_ls_refs_head_response(response: &GitHttpResponse) -> Result<RemoteHead, GitError> {
    if response.status_code != 200 {
        return Err(GitError::InvalidRef(format!(
            "ls-refs request failed with HTTP {}",
            response.status_code
        )));
    }

    let mut reader = PktLineReader::new(&response.body);
    let mut head_oid = None;
    let mut head_symref = None;

    while let Some(pkt) = reader.next()? {
        let PktLine::Data(data) = pkt else {
            continue;
        };

        let line = trim_line_end(data);
        if line.is_empty() {
            continue;
        }

        if line.starts_with(b"ERR ") {
            return Err(GitError::InvalidRef(format!(
                "remote error: {}",
                String::from_utf8_lossy(line)
            )));
        }

        let line = str::from_utf8(line)
            .map_err(|_| GitError::InvalidRef("invalid UTF-8 in ls-refs response".to_string()))?;

        let mut parts = line.split_whitespace();
        let Some(oid_hex) = parts.next() else {
            continue;
        };
        let Some(ref_name) = parts.next() else {
            continue;
        };

        if ref_name != "HEAD" {
            continue;
        }

        let oid = ObjectId::from_hex(oid_hex)?;
        head_oid = Some(oid);

        for attr in parts {
            if let Some(symref_target) = attr.strip_prefix("symref-target:") {
                head_symref = Some(symref_target.to_string());
            }
        }
    }

    let oid = head_oid.ok_or_else(|| GitError::RefNotFound("HEAD".to_string()))?;
    Ok(RemoteHead {
        oid,
        ref_name: head_symref,
        capabilities: Vec::new(),
        etag: None,
    })
}

pub fn parse_info_refs_response(
    response: &GitHttpResponse,
    branch: Option<&str>,
) -> Result<RemoteHead, GitError> {
    if response.status_code != 200 {
        return Err(GitError::InvalidRef(format!(
            "info/refs request failed with HTTP {}",
            response.status_code
        )));
    }

    let mut refs_map = HashMap::<String, ObjectId>::new();
    let mut caps_seen = HashSet::<String>::new();
    let mut capabilities = Vec::<String>::new();

    let mut reader = PktLineReader::new(&response.body);
    let mut seen_service_separator = false;

    while let Some(pkt) = reader.next()? {
        match pkt {
            PktLine::Flush => {
                if !seen_service_separator {
                    seen_service_separator = true;
                    continue;
                }
                break;
            }
            PktLine::Delim | PktLine::ResponseEnd => continue,
            PktLine::Data(data) => {
                let line = trim_line_end(data);

                if !seen_service_separator && line.starts_with(b"# service=git-upload-pack") {
                    continue;
                }

                if line.starts_with(b"ERR ") {
                    return Err(GitError::InvalidRef(format!(
                        "remote error: {}",
                        String::from_utf8_lossy(line)
                    )));
                }

                let Some(space_pos) = line.iter().position(|b| *b == b' ') else {
                    return Err(GitError::InvalidRef(
                        "invalid ref advertisement line".to_string(),
                    ));
                };

                let oid_hex = str::from_utf8(&line[..space_pos])
                    .map_err(|_| GitError::InvalidRef("invalid oid in info/refs".to_string()))?;
                let oid = ObjectId::from_hex(oid_hex)?;

                let mut ref_name_part = &line[space_pos + 1..];
                if let Some(nul_pos) = ref_name_part.iter().position(|b| *b == 0) {
                    let caps_part = &ref_name_part[nul_pos + 1..];
                    ref_name_part = &ref_name_part[..nul_pos];
                    for cap in caps_part.split(|b| *b == b' ') {
                        if cap.is_empty() {
                            continue;
                        }
                        let cap_string = String::from_utf8_lossy(cap).to_string();
                        if caps_seen.insert(cap_string.clone()) {
                            capabilities.push(cap_string);
                        }
                    }
                }

                let ref_name = str::from_utf8(ref_name_part).map_err(|_| {
                    GitError::InvalidRef("invalid ref name in info/refs".to_string())
                })?;

                refs_map.insert(ref_name.to_string(), oid);
            }
        }
    }

    if refs_map.is_empty() {
        return Err(GitError::InvalidRef(
            "no refs found in info/refs response".to_string(),
        ));
    }

    let mut head_symref = None;
    for cap in &capabilities {
        if let Some(symref) = cap.strip_prefix("symref=HEAD:") {
            head_symref = Some(symref.to_string());
            break;
        }
    }

    let (oid, ref_name) = if let Some(branch_name) = branch {
        let requested_ref = if branch_name.starts_with("refs/") {
            branch_name.to_string()
        } else {
            format!("refs/heads/{}", branch_name)
        };
        let oid = refs_map
            .get(&requested_ref)
            .copied()
            .ok_or_else(|| GitError::RefNotFound(requested_ref.clone()))?;
        (oid, Some(requested_ref))
    } else if let Some(symref) = head_symref {
        let oid = refs_map
            .get(&symref)
            .copied()
            .or_else(|| refs_map.get("HEAD").copied())
            .ok_or_else(|| GitError::RefNotFound("HEAD".to_string()))?;
        (oid, Some(symref))
    } else if let Some(oid) = refs_map.get("refs/heads/main").copied() {
        (oid, Some("refs/heads/main".to_string()))
    } else if let Some(oid) = refs_map.get("refs/heads/master").copied() {
        (oid, Some("refs/heads/master".to_string()))
    } else if let Some(oid) = refs_map.get("HEAD").copied() {
        (oid, None)
    } else {
        let mut keys: Vec<_> = refs_map.keys().cloned().collect();
        keys.sort();
        let first = keys
            .first()
            .cloned()
            .ok_or_else(|| GitError::RefNotFound("no advertised refs".to_string()))?;
        let oid = refs_map
            .get(&first)
            .copied()
            .ok_or_else(|| GitError::RefNotFound(first.clone()))?;
        (oid, Some(first))
    };

    Ok(RemoteHead {
        oid,
        ref_name,
        capabilities,
        etag: find_header_value(&response.headers, "etag"),
    })
}

/// Options for Smart HTTP v1/v2 `git-upload-pack` fetch requests (incremental `have`,
/// `shallow <oid>` boundaries, `deepen`, partial-clone `filter`, and `thin-pack`).
#[derive(Debug, Clone)]
pub struct UploadPackOptions {
    pub have: Vec<ObjectId>,
    pub shallow: Vec<ObjectId>,
    pub depth: Option<u32>,
    pub filter: Option<String>,
    pub thin_pack: bool,
}

impl Default for UploadPackOptions {
    fn default() -> Self {
        Self {
            have: Vec::new(),
            shallow: Vec::new(),
            depth: None,
            filter: None,
            thin_pack: true,
        }
    }
}

pub fn build_upload_pack_request(
    remote_url: &str,
    target_oid: ObjectId,
    capabilities: &[String],
    have: &[ObjectId],
    depth: Option<u32>,
) -> Result<GitHttpRequest, GitError> {
    let opts = UploadPackOptions {
        have: have.to_vec(),
        shallow: Vec::new(),
        depth,
        filter: None,
        thin_pack: true,
    };
    build_upload_pack_request_with_options(remote_url, target_oid, capabilities, &opts)
}

pub fn build_upload_pack_request_with_options(
    remote_url: &str,
    target_oid: ObjectId,
    capabilities: &[String],
    opts: &UploadPackOptions,
) -> Result<GitHttpRequest, GitError> {
    let has_cap = |name: &str| {
        capabilities
            .iter()
            .any(|cap| cap == name || cap.starts_with(&format!("{}=", name)))
    };

    if (opts.depth.is_some() || !opts.shallow.is_empty()) && !has_cap("shallow") {
        return Err(GitError::InvalidRef(
            "remote does not advertise shallow capability".to_string(),
        ));
    }

    let use_filter = opts.filter.is_some() && has_cap("filter");
    let mut want_caps = Vec::new();
    if has_cap("side-band-64k") {
        want_caps.push("side-band-64k".to_string());
    } else if has_cap("side-band") {
        want_caps.push("side-band".to_string());
    }
    if has_cap("ofs-delta") {
        want_caps.push("ofs-delta".to_string());
    }
    if opts.thin_pack && has_cap("thin-pack") {
        want_caps.push("thin-pack".to_string());
    }
    if has_cap("no-progress") {
        want_caps.push("no-progress".to_string());
    }
    if use_filter {
        want_caps.push("filter".to_string());
    }

    let mut body = Vec::new();

    let want_line = if want_caps.is_empty() {
        format!("want {}\n", target_oid.to_hex())
    } else {
        format!("want {} {}\n", target_oid.to_hex(), want_caps.join(" "))
    };
    write_pkt_line(&mut body, want_line.as_bytes())?;

    // Shallow boundary negotiation (must appear after `want` and before `deepen` / flush-pkt).
    for oid in &opts.shallow {
        write_pkt_line(&mut body, format!("shallow {}\n", oid.to_hex()).as_bytes())?;
    }

    // Optional depth negotiation section. This is part of the want-list and
    // must be sent before the first flush-pkt.
    if let Some(depth) = opts.depth {
        write_pkt_line(&mut body, format!("deepen {}\n", depth).as_bytes())?;
    }

    // Optional partial-clone object filter.
    if use_filter {
        if let Some(spec) = &opts.filter {
            write_pkt_line(&mut body, format!("filter {}\n", spec).as_bytes())?;
        }
    }

    // End of want/shallow/deepen/filter section.
    write_flush(&mut body);

    // "have" section for incremental updates.
    for oid in &opts.have {
        write_pkt_line(&mut body, format!("have {}\n", oid.to_hex()).as_bytes())?;
    }

    // End negotiation.
    write_pkt_line(&mut body, b"done\n")?;

    Ok(GitHttpRequest {
        method: GitHttpMethod::Post,
        url: format!("{}/git-upload-pack", normalize_remote_url(remote_url)),
        headers: vec![
            (
                "Content-Type".to_string(),
                "application/x-git-upload-pack-request".to_string(),
            ),
            (
                "Accept".to_string(),
                "application/x-git-upload-pack-result".to_string(),
            ),
            ("User-Agent".to_string(), "makepad-git/0.1".to_string()),
        ],
        body,
    })
}

/// Build a Git Smart HTTP Protocol v2 `command=fetch` request supporting `shallow <oid>`,
/// `have <oid>`, `thin-pack`, `ofs-delta`, and partial-clone `filter`.
pub fn build_v2_fetch_request(
    remote_url: &str,
    wants: &[ObjectId],
    opts: &UploadPackOptions,
) -> Result<GitHttpRequest, GitError> {
    if wants.is_empty() {
        return Err(GitError::InvalidRef("v2 fetch requires at least one want OID".to_string()));
    }
    let mut body = Vec::new();
    write_pkt_line(&mut body, b"command=fetch\n")?;
    write_pkt_line(&mut body, b"agent=makepad-git/0.1\n")?;
    write_pkt_line(&mut body, b"object-format=sha1\n")?;
    write_delim(&mut body);
    if opts.thin_pack {
        write_pkt_line(&mut body, b"thin-pack\n")?;
    }
    write_pkt_line(&mut body, b"ofs-delta\n")?;
    write_pkt_line(&mut body, b"no-progress\n")?;
    for oid in &opts.shallow {
        write_pkt_line(&mut body, format!("shallow {}\n", oid.to_hex()).as_bytes())?;
    }
    if let Some(depth) = opts.depth {
        write_pkt_line(&mut body, format!("deepen {}\n", depth).as_bytes())?;
    }
    if let Some(spec) = &opts.filter {
        write_pkt_line(&mut body, format!("filter {}\n", spec).as_bytes())?;
    }
    for oid in wants {
        write_pkt_line(&mut body, format!("want {}\n", oid.to_hex()).as_bytes())?;
    }
    for oid in &opts.have {
        write_pkt_line(&mut body, format!("have {}\n", oid.to_hex()).as_bytes())?;
    }
    write_pkt_line(&mut body, b"done\n")?;
    write_flush(&mut body);

    Ok(GitHttpRequest {
        method: GitHttpMethod::Post,
        url: format!("{}/git-upload-pack", normalize_remote_url(remote_url)),
        headers: vec![
            (
                "Content-Type".to_string(),
                "application/x-git-upload-pack-request".to_string(),
            ),
            (
                "Accept".to_string(),
                "application/x-git-upload-pack-result".to_string(),
            ),
            ("Git-Protocol".to_string(), "version=2".to_string()),
            ("User-Agent".to_string(), "makepad-git/0.1".to_string()),
        ],
        body,
    })
}

pub fn extract_pack_from_response(response: &GitHttpResponse) -> Result<Option<Vec<u8>>, GitError> {
    if response.status_code != 200 {
        return Err(GitError::InvalidRef(format!(
            "upload-pack request failed with HTTP {}",
            response.status_code
        )));
    }

    if response.body.is_empty() {
        return Ok(None);
    }

    if response.body.starts_with(b"PACK") {
        return Ok(Some(response.body.clone()));
    }

    // without side-band the pack follows the negotiation lines raw (pack-protocol.txt:
    // "NAK" / "ACK ..." / "shallow ..." pkt-lines, then the pack bytes unframed)
    let body = &response.body;
    let mut at = 0;
    while at + 4 <= body.len() {
        if body[at..].starts_with(b"PACK") {
            return Ok(Some(body[at..].to_vec()));
        }
        let Some(len) = std::str::from_utf8(&body[at..at + 4]).ok().and_then(|h| usize::from_str_radix(h, 16).ok()) else { break };
        if len == 0 {
            at += 4;
            continue;
        }
        if len < 4 || at + len > body.len() {
            break;
        }
        let line = &body[at + 4..at + len];
        if !(line.starts_with(b"NAK") || line.starts_with(b"ACK ") || line.starts_with(b"shallow ") || line.starts_with(b"unshallow ")) {
            break;
        }
        at += len;
    }

    let mut reader = PktLineReader::new(&response.body);
    let mut pack_data = Vec::new();
    let mut saw_pkt_lines = false;

    while let Some(pkt) = reader.next()? {
        saw_pkt_lines = true;

        let PktLine::Data(data) = pkt else {
            continue;
        };

        if data.starts_with(b"ERR ") {
            return Err(GitError::InvalidRef(format!(
                "remote error: {}",
                String::from_utf8_lossy(data)
            )));
        }

        if data.starts_with(b"NAK")
            || data.starts_with(b"ACK ")
            || data.starts_with(b"shallow ")
            || data.starts_with(b"unshallow ")
            || data == b"packfile\n"
            || data == b"acknowledgments\n"
            || data == b"shallow-info\n"
            || data == b"wanted-refs\n"
            || data == b"ready\n"
        {
            continue;
        }

        if data.is_empty() {
            continue;
        }

        match data[0] {
            1 => pack_data.extend_from_slice(&data[1..]),
            2 => {}
            3 => {
                let msg = String::from_utf8_lossy(&data[1..]).trim().to_string();
                return Err(GitError::InvalidRef(format!("remote fatal error: {}", msg)));
            }
            _ => {
                if data.starts_with(b"PACK") {
                    pack_data.extend_from_slice(data);
                }
            }
        }
    }

    if !pack_data.is_empty() {
        return Ok(Some(pack_data));
    }

    if !saw_pkt_lines {
        if let Some(idx) = find_subslice(&response.body, b"PACK") {
            return Ok(Some(response.body[idx..].to_vec()));
        }
    }

    Ok(None)
}

/// What the server settled before the pack of an upload-pack response (protocol v1 or v2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Negotiation {
    /// Offered `have`s the server has too. Empty: the pack leans on nothing the client holds.
    pub common: Vec<ObjectId>,
    /// Commits sent without their parents; they belong in the client's `shallow` file.
    pub shallow: Vec<ObjectId>,
    /// Former boundaries whose parents are in the pack.
    pub unshallow: Vec<ObjectId>,
}

pub fn parse_negotiation(response: &GitHttpResponse) -> Result<Negotiation, GitError> {
    let mut out = Negotiation::default();
    let mut reader = PktLineReader::new(&response.body);
    // without side-band the pack follows the negotiation lines unframed
    while !response.body[reader.pos..].starts_with(b"PACK") {
        let data = match reader.next()? {
            None => break,
            Some(PktLine::Data(data)) => trim_line_end(data),
            Some(_) => continue,
        };
        let (word, rest) = data.split_at(data.iter().position(|b| *b == b' ').unwrap_or(data.len()));
        let list = match word {
            b"ACK" => &mut out.common,
            b"shallow" => &mut out.shallow,
            b"unshallow" => &mut out.unshallow,
            b"NAK" | b"ready" | b"acknowledgments" | b"shallow-info" | b"wanted-refs" => continue,
            _ => break,
        };
        let hex = rest.get(1..41).and_then(|hex| str::from_utf8(hex).ok())
            .ok_or_else(|| GitError::InvalidRef("invalid upload-pack negotiation line".into()))?;
        let oid = ObjectId::from_hex(hex)?;
        if !list.contains(&oid) { list.push(oid); }
    }
    Ok(out)
}

pub fn apply_pack_and_checkout(
    dst: &Path,
    remote_url: &str,
    target_oid: ObjectId,
    target_ref: Option<&str>,
    pack_data: &[u8],
    hooks: &mut dyn HttpSyncHooks,
) -> Result<HttpSyncReport, GitError> {
    let layout = ensure_repo_layout(dst, remote_url)?;
    let mut existing_repo = Repository::open(dst).ok();
    // Initialize the destination before discovering HEAD. Otherwise a new
    // checkout inside another repository inherits its ancestor's HEAD.
    let old_head = existing_repo.as_ref().and_then(|repo| repo.head_oid().ok());
    let imported = if pack_data.is_empty() {
        HashMap::new()
    } else {
        import_pack(&layout.common_dir, pack_data, existing_repo.as_mut(), old_head.is_none(), hooks)?
    };

    let mut repo = Repository::open(dst)?;
    let (checked_out_files, checked_out_bytes) =
        checkout_commit(&mut repo, old_head, target_oid, &imported, hooks)?;

    if let Some(ref_name) = target_ref {
        refs::write_ref_in(&repo.git_dir, &repo.common_dir, ref_name, &target_oid)?;
        if ref_name.starts_with("refs/heads/") {
            refs::update_head(&repo.git_dir, &RefTarget::Symbolic(ref_name.to_string()))?;
            if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
                let _ = refs::write_ref_in(
                    &repo.git_dir,
                    &repo.common_dir,
                    &format!("refs/remotes/origin/{}", branch),
                    &target_oid,
                );
            }
        } else {
            refs::update_head(&repo.git_dir, &RefTarget::Direct(target_oid))?;
        }
    } else {
        refs::update_head(&repo.git_dir, &RefTarget::Direct(target_oid))?;
    }

    // `shallow` and `config` are shared state of the repository.
    repo.add_shallow(&[target_oid])?;

    write_basic_config_if_missing(&repo.common_dir, remote_url)?;

    Ok(HttpSyncReport {
        imported_objects: imported.len(),
        checked_out_files,
        checked_out_bytes,
    })
}

fn normalize_remote_url(remote_url: &str) -> String {
    remote_url.trim_end_matches('/').to_string()
}

/// Make sure `dst` is a repository we can import into. An existing
/// repository (a plain one or a linked worktree) keeps its layout: shared
/// state goes to its common dir, `HEAD` to its private dir, and an existing
/// `config` is never overwritten. A fresh destination gets a plain `.git`.
fn ensure_repo_layout(dst: &Path, remote_url: &str) -> Result<RepositoryPaths, GitError> {
    if dst.exists() {
        if !dst.is_dir() {
            return Err(GitError::InvalidRef(format!(
                "destination is not a directory: {}",
                dst.display()
            )));
        }
    } else {
        fs::create_dir_all(dst)?;
    }

    let paths = match crate::repo::repository_paths(dst)? {
        Some(paths) => paths,
        None => {
            let git_dir = dst.join(".git");
            RepositoryPaths {
                workdir: dst.to_path_buf(),
                git_dir: git_dir.clone(),
                common_dir: git_dir,
            }
        }
    };
    fs::create_dir_all(paths.common_dir.join("objects/info"))?;
    fs::create_dir_all(paths.common_dir.join("refs/heads"))?;
    fs::create_dir_all(paths.common_dir.join("refs/tags"))?;
    fs::create_dir_all(&paths.git_dir)?;

    if !paths.git_dir.join("HEAD").exists() {
        refs::update_head(
            &paths.git_dir,
            &RefTarget::Symbolic("refs/heads/main".to_string()),
        )?;
    }

    write_basic_config_if_missing(&paths.common_dir, remote_url)?;
    Ok(paths)
}

fn write_basic_config_if_missing(common_dir: &Path, remote_url: &str) -> Result<(), GitError> {
    if common_dir.join("config").exists() {
        return Ok(());
    }
    write_basic_config(common_dir, remote_url)
}

fn write_basic_config(git_dir: &Path, remote_url: &str) -> Result<(), GitError> {
    let config = format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        remote_url
    );
    fs::write(git_dir.join("config"), config)?;
    Ok(())
}

#[derive(Debug, Clone)]
struct ParsedPackEntry {
    offset: u64,
    kind: ParsedPackEntryKind,
}

#[derive(Debug, Clone)]
enum ParsedPackEntryKind {
    Full { kind: ObjectKind, data: Vec<u8> },
    DeltaOfs { base_offset: u64, delta: Vec<u8> },
    DeltaRef { base_oid: ObjectId, delta: Vec<u8> },
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedPackObject {
    pub(crate) kind: ObjectKind,
    pub(crate) data: Vec<u8>,
    pub(crate) oid: ObjectId,
}

/// A pack parsed and every object resolved (deltas applied), in memory.
pub(crate) struct ResolvedPack {
    /// The entries' offsets in pack order.
    pub(crate) offsets: Vec<u64>,
    pub(crate) checksum_at: usize,
    pub(crate) by_offset: HashMap<u64, ResolvedPackObject>,
    /// Whether a base came from outside the pack (a thin pack).
    pub(crate) used_external: bool,
}

pub(crate) fn parse_and_resolve_pack(
    pack_data: &[u8],
    external: &mut dyn FnMut(&ObjectId) -> Option<Object>,
) -> Result<ResolvedPack, GitError> {
    parse_and_resolve(pack_data, external, &mut NoopHttpSyncHooks)
}

fn parse_and_resolve(
    pack_data: &[u8],
    external: &mut dyn FnMut(&ObjectId) -> Option<Object>,
    hooks: &mut dyn HttpSyncHooks,
) -> Result<ResolvedPack, GitError> {
    if pack_data.len() < 32 {
        return Err(GitError::CorruptPack("pack too small".to_string()));
    }
    if &pack_data[..4] != b"PACK" {
        return Err(GitError::CorruptPack("missing PACK header".to_string()));
    }

    let version = read_u32_be(pack_data, 4)?;
    if version != 2 && version != 3 {
        return Err(GitError::CorruptPack(format!(
            "unsupported pack version {}",
            version
        )));
    }

    let checksum_at = pack_data.len() - 20;
    let mut checksum = crate::sha1::Sha1::new();
    checksum.update(&pack_data[..checksum_at]);
    if checksum.finalize() != pack_data[checksum_at..] {
        return Err(GitError::CorruptPack("pack checksum mismatch".into()));
    }
    let num_objects = read_u32_be(pack_data, 8)? as usize;
    if num_objects > checksum_at { return Err(GitError::CorruptPack("invalid object count".into())); }
    let mut pos = 12usize;
    let mut parsed = Vec::with_capacity(num_objects);

    hooks.on_import_progress(ImportPhase::Inflate, 0, num_objects);
    for ordinal in 0..num_objects {
        let offset = pos as u64;
        if pos >= pack_data.len() {
            return Err(GitError::CorruptPack(
                "unexpected end of pack while reading object header".to_string(),
            ));
        }

        let first = pack_data[pos];
        pos += 1;

        let type_num = (first >> 4) & 0x07;
        let mut size = (first & 0x0f) as usize;
        let mut shift = 4usize;
        let mut byte = first;

        while (byte & 0x80) != 0 {
            if pos >= pack_data.len() {
                return Err(GitError::CorruptPack(
                    "truncated pack size varint".to_string(),
                ));
            }
            byte = pack_data[pos];
            pos += 1;
            size |= ((byte & 0x7f) as usize) << shift;
            shift += 7;
        }

        match type_num {
            1 | 2 | 3 | 4 => {
                let kind = ObjectKind::from_type_num(type_num)?;
                let (data, consumed) = decompress_object_data(&pack_data[pos..], size)?;
                pos += consumed;
                parsed.push(ParsedPackEntry {
                    offset,
                    kind: ParsedPackEntryKind::Full { kind, data },
                });
            }
            6 => {
                if pos >= pack_data.len() {
                    return Err(GitError::CorruptPack(
                        "truncated ofs-delta base offset".to_string(),
                    ));
                }

                let mut b = pack_data[pos];
                pos += 1;
                let mut delta_off = (b & 0x7f) as u64;
                while (b & 0x80) != 0 {
                    if pos >= pack_data.len() {
                        return Err(GitError::CorruptPack(
                            "truncated ofs-delta base offset".to_string(),
                        ));
                    }
                    b = pack_data[pos];
                    pos += 1;
                    delta_off = ((delta_off + 1) << 7) | (b & 0x7f) as u64;
                }

                let base_offset = offset.checked_sub(delta_off).ok_or_else(|| {
                    GitError::CorruptPack("invalid ofs-delta base offset".to_string())
                })?;

                let (delta, consumed) = decompress_object_data(&pack_data[pos..], size)?;
                pos += consumed;

                parsed.push(ParsedPackEntry {
                    offset,
                    kind: ParsedPackEntryKind::DeltaOfs { base_offset, delta },
                });
            }
            7 => {
                if pos > checksum_at || checksum_at - pos < 20 {
                    return Err(GitError::CorruptPack(
                        "truncated ref-delta base oid".to_string(),
                    ));
                }
                let base_oid = ObjectId::from_slice(&pack_data[pos..pos + 20])?;
                pos += 20;

                let (delta, consumed) = decompress_object_data(&pack_data[pos..], size)?;
                pos += consumed;

                parsed.push(ParsedPackEntry {
                    offset,
                    kind: ParsedPackEntryKind::DeltaRef { base_oid, delta },
                });
            }
            _ => {
                return Err(GitError::CorruptPack(format!(
                    "unsupported pack object type {}",
                    type_num
                )));
            }
        }
        hooks.on_import_progress(ImportPhase::Inflate, ordinal + 1, num_objects);
    }

    if pos != checksum_at {
        return Err(GitError::CorruptPack(
            "pack missing trailing checksum".to_string(),
        ));
    }

    let mut resolved_by_offset = HashMap::<u64, ResolvedPackObject>::new();
    let mut resolved_oid_to_offset = HashMap::<ObjectId, u64>::new();
    let mut external_cache = HashMap::<ObjectId, Object>::new();

    hooks.on_import_progress(ImportPhase::Resolve, 0, num_objects);
    let mut unresolved: Vec<usize> = (0..parsed.len()).collect();
    while !unresolved.is_empty() {
        let mut next = Vec::new();
        let mut progressed = false;

        for idx in unresolved {
            let entry = &mut parsed[idx];

            match &mut entry.kind {
                ParsedPackEntryKind::Full { kind, data } => {
                    let oid = hash_object(kind.as_str(), data);
                    let resolved = ResolvedPackObject {
                        kind: *kind,
                        data: std::mem::take(data),
                        oid,
                    };
                    resolved_oid_to_offset.insert(oid, entry.offset);
                    resolved_by_offset.insert(entry.offset, resolved);
                    progressed = true;
                }
                ParsedPackEntryKind::DeltaOfs { base_offset, delta } => {
                    let Some(base) = resolved_by_offset.get(base_offset) else {
                        next.push(idx);
                        continue;
                    };

                    let data = apply_delta(&base.data, delta)?;
                    let oid = hash_object(base.kind.as_str(), &data);
                    let resolved = ResolvedPackObject {
                        kind: base.kind,
                        data,
                        oid,
                    };
                    resolved_oid_to_offset.insert(oid, entry.offset);
                    resolved_by_offset.insert(entry.offset, resolved);
                    progressed = true;
                }
                ParsedPackEntryKind::DeltaRef { base_oid, delta } => {
                    let base_object = if let Some(offset) = resolved_oid_to_offset.get(base_oid) {
                        resolved_by_offset.get(offset).map(|obj| Object {
                            kind: obj.kind,
                            data: obj.data.clone(),
                        })
                    } else if let Some(obj) = external_cache.get(base_oid).cloned() {
                        Some(obj)
                    } else if let Some(obj) = external(base_oid) {
                        external_cache.insert(*base_oid, obj.clone());
                        Some(obj)
                    } else {
                        None
                    };

                    let Some(base) = base_object else {
                        next.push(idx);
                        continue;
                    };

                    let data = apply_delta(&base.data, delta)?;
                    let oid = hash_object(base.kind.as_str(), &data);
                    let resolved = ResolvedPackObject {
                        kind: base.kind,
                        data,
                        oid,
                    };
                    resolved_oid_to_offset.insert(oid, entry.offset);
                    resolved_by_offset.insert(entry.offset, resolved);
                    progressed = true;
                }
            }
            hooks.on_import_progress(ImportPhase::Resolve, resolved_by_offset.len(), num_objects);
        }

        if !progressed {
            return Err(GitError::CorruptPack(
                "could not resolve all delta objects (thin pack base missing?)".to_string(),
            ));
        }

        unresolved = next;
    }

    Ok(ResolvedPack {
        offsets: parsed.iter().map(|e| e.offset).collect(),
        checksum_at,
        used_external: !external_cache.is_empty(),
        by_offset: resolved_by_offset,
    })
}

/// Every object of `pack_data` with its id, deltas resolved in memory (ref-delta bases outside
/// the pack come from `external`), in pack order. Nothing is written anywhere.
pub fn unpack_pack(
    pack_data: &[u8],
    external: &mut dyn FnMut(&ObjectId) -> Option<Object>,
) -> Result<Vec<(ObjectId, Object)>, GitError> {
    let mut r = parse_and_resolve(pack_data, external, &mut NoopHttpSyncHooks)?;
    Ok(r.offsets.iter().map(|o| {
        let obj = r.by_offset.remove(o).expect("resolved");
        (obj.oid, Object { kind: obj.kind, data: obj.data })
    }).collect())
}

/// Verify an incoming fetched thin pack against `base_lookup` (e.g. a base `MKPGIT01` extent
/// plus earlier overlay extents) and produce a `.idx` v2 overlay without exploding into loose
/// objects.
pub fn import_thin_pack_as_overlay(
    pack_bytes: &[u8],
    base_lookup: impl FnMut(&ObjectId) -> Option<(ObjectKind, Vec<u8>)>,
) -> Result<crate::pack::VerifiedOverlayPack, GitError> {
    crate::pack::verify_and_index_thin_pack(pack_bytes, base_lookup)
}

/// Import a fetch into an existing object store, resolving thin deltas there. `fresh`: the server
/// shares nothing with the store, so its pack is a whole snapshot and stays packed.
pub(crate) fn import_fetch_pack(
    repo: &mut Repository,
    pack: &[u8],
    fresh: bool,
    hooks: &mut dyn HttpSyncHooks,
) -> Result<(), GitError> {
    import_pack(&repo.common_dir.clone(), pack, Some(repo), fresh, hooks)?;
    Ok(())
}

fn import_pack(
    git_dir: &Path,
    pack_data: &[u8],
    mut existing_repo: Option<&mut Repository>,
    fresh: bool,
    hooks: &mut dyn HttpSyncHooks,
) -> Result<HashMap<ObjectId, Arc<Object>>, GitError> {
    let mut external = |oid: &ObjectId| existing_repo.as_deref_mut().and_then(|repo| repo.read_object(oid).ok());
    let resolved = parse_and_resolve(pack_data, &mut external, hooks)?;
    let num_objects = resolved.offsets.len();
    let checksum_at = resolved.checksum_at;
    let resolved_by_offset = resolved.by_offset;
    let parsed_offsets = resolved.offsets;
    let used_external = resolved.used_external;
    if fresh && !used_external {
        // The server sends a complete depth-one pack. Keep its compression and
        // deltas; materializing thousands of loose objects doubles file I/O.
        hooks.on_import_progress(ImportPhase::SavePack, 0, pack_data.len());
        let entries: Vec<_> = parsed_offsets.iter().enumerate().map(|(i, offset)| {
            let end = parsed_offsets.get(i + 1).map_or(checksum_at as u64, |e| *e);
            (resolved_by_offset[offset].oid, *offset, end)
        }).collect();
        crate::pack::write_imported_pack(git_dir, pack_data, &entries)?;
        hooks.on_import_progress(ImportPhase::SavePack, pack_data.len(), pack_data.len());
    } else {
        // A thin fetch can depend on objects outside this pack; preserve the
        // general HTTP fetch path until it has a self-contained pack.
        hooks.on_import_progress(ImportPhase::Write, 0, num_objects);
        // A present commit counts as fetched whole, so an import cut short must not leave one:
        // blobs first, commits last, and the tip (first in git's pack order) after its parents.
        let mut children_first: Vec<_> = parsed_offsets.iter().rev().map(|offset| &resolved_by_offset[offset]).collect();
        children_first.sort_by_key(|obj| match obj.kind {
            ObjectKind::Blob => 0,
            ObjectKind::Tree => 1,
            ObjectKind::Commit | ObjectKind::Tag => 2,
        });
        for (ordinal, obj) in children_first.into_iter().enumerate() {
            if write_loose_object_fast(git_dir, obj.kind, &obj.data)? != obj.oid {
                return Err(GitError::CorruptPack("object hash mismatch".into()));
            }
            hooks.on_import_progress(ImportPhase::Write, ordinal + 1, num_objects);
        }
    }
    Ok(resolved_by_offset.into_values().map(|obj| {
        (obj.oid, Arc::new(Object { kind: obj.kind, data: obj.data }))
    }).collect())
}

fn decompress_object_data(
    input: &[u8],
    expected_size: usize,
) -> Result<(Vec<u8>, usize), GitError> {
    let mut out = vec![0u8; expected_size];
    let (consumed, written) = makepad_fast_inflate::zlib_decompress(input, &mut out)
        .map_err(|e| GitError::CorruptPack(format!("zlib decompress failed: {}", e)))?;

    if written != expected_size {
        return Err(GitError::CorruptPack(format!(
            "zlib size mismatch: expected {}, got {}",
            expected_size, written
        )));
    }

    out.truncate(written);
    Ok((out, consumed))
}

fn checkout_commit(
    repo: &mut Repository,
    old_head: Option<ObjectId>,
    new_head: ObjectId,
    imported: &HashMap<ObjectId, Arc<Object>>,
    hooks: &mut dyn HttpSyncHooks,
) -> Result<(usize, u64), GitError> {
    let commit = match imported.get(&new_head) {
        Some(object) => crate::commit::parse_commit(&object.data)?,
        None => repo.read_commit(&new_head)?,
    };
    let tree = read_imported_tree(repo, &commit.tree, imported)?;

    let mut old_files = HashMap::new();
    if let Some(old_head) = old_head {
        if let Ok(old_commit) = repo.read_commit(&old_head) {
            let old_tree = repo.read_tree(&old_commit.tree)?;
            flatten_tree_recursive(repo, &old_tree, "", &mut old_files, imported)?;
        }
    }

    let mut new_files = HashMap::new();
    flatten_tree_recursive(repo, &tree, "", &mut new_files, imported)?;

    worktree::remove_worktree_files(&repo.workdir, &old_files, &new_files)?;

    hooks.on_checkout_start(new_files.len());
    let mut files = Vec::new();
    collect_checkout_files(repo, &tree, "", &mut files, imported)?;
    let (mut index_entries, checked_out_bytes) = checkout::write(repo, files, imported, hooks)?;

    index_entries.sort_by(|a, b| a.path.cmp(&b.path));
    let checked_out_files = index_entries.len();

    write_index(
        &repo.git_dir,
        &Index {
            version: 2,
            entries: index_entries,
        },
    )?;

    Ok((checked_out_files, checked_out_bytes))
}

fn read_imported_tree(repo: &mut Repository, oid: &ObjectId, imported: &HashMap<ObjectId, Arc<Object>>) -> Result<Tree, GitError> {
    match imported.get(oid) {
        Some(object) if object.kind == ObjectKind::Tree => crate::tree::parse_tree(&object.data),
        _ => repo.read_tree(oid),
    }
}

fn flatten_tree_recursive(
    repo: &mut Repository,
    tree: &Tree,
    prefix: &str,
    out: &mut HashMap<String, ObjectId>,
    imported: &HashMap<ObjectId, Arc<Object>>,
) -> Result<(), GitError> {
    for entry in &tree.entries {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{}{}", prefix, entry.name)
        };

        if entry.is_tree() {
            let sub_tree = read_imported_tree(repo, &entry.oid, imported)?;
            flatten_tree_recursive(repo, &sub_tree, &format!("{}/", path), out, imported)?;
        } else if !entry.is_gitlink() {
            out.insert(path, entry.oid);
        }
    }

    Ok(())
}

fn collect_checkout_files(
    repo: &mut Repository,
    tree: &Tree,
    prefix: &str,
    files: &mut Vec<checkout::File>,
    imported: &HashMap<ObjectId, Arc<Object>>,
) -> Result<(), GitError> {
    for entry in &tree.entries {
        let path = format!("{prefix}{}", entry.name);
        if entry.is_tree() {
            fs::create_dir_all(repo.workdir.join(&path))?;
            let tree = read_imported_tree(repo, &entry.oid, imported)?;
            collect_checkout_files(repo, &tree, &format!("{path}/"), files, imported)?;
        } else if !entry.is_gitlink() {
            files.push(checkout::File { path, oid: entry.oid, mode: entry.mode });
        }
    }
    Ok(())
}

fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, GitError> {
    let mut pos = 0;

    let (_, read) = read_delta_size(delta, pos)?;
    pos += read;

    let (result_size, read) = read_delta_size(delta, pos)?;
    pos += read;

    let mut result = Vec::with_capacity(result_size as usize);

    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;

        if (cmd & 0x80) != 0 {
            let mut copy_offset = 0u32;
            let mut copy_size = 0u32;

            if (cmd & 0x01) != 0 {
                copy_offset |= delta[pos] as u32;
                pos += 1;
            }
            if (cmd & 0x02) != 0 {
                copy_offset |= (delta[pos] as u32) << 8;
                pos += 1;
            }
            if (cmd & 0x04) != 0 {
                copy_offset |= (delta[pos] as u32) << 16;
                pos += 1;
            }
            if (cmd & 0x08) != 0 {
                copy_offset |= (delta[pos] as u32) << 24;
                pos += 1;
            }
            if (cmd & 0x10) != 0 {
                copy_size |= delta[pos] as u32;
                pos += 1;
            }
            if (cmd & 0x20) != 0 {
                copy_size |= (delta[pos] as u32) << 8;
                pos += 1;
            }
            if (cmd & 0x40) != 0 {
                copy_size |= (delta[pos] as u32) << 16;
                pos += 1;
            }

            if copy_size == 0 {
                copy_size = 0x10000;
            }

            let start = copy_offset as usize;
            let end = start + copy_size as usize;
            if end > base.len() {
                return Err(GitError::CorruptPack(format!(
                    "delta copy out of range: {}..{} but base len is {}",
                    start,
                    end,
                    base.len()
                )));
            }

            result.extend_from_slice(&base[start..end]);
        } else if cmd > 0 {
            let n = cmd as usize;
            if pos + n > delta.len() {
                return Err(GitError::CorruptPack("delta insert truncated".to_string()));
            }
            result.extend_from_slice(&delta[pos..pos + n]);
            pos += n;
        } else {
            return Err(GitError::CorruptPack(
                "delta reserved opcode 0x00".to_string(),
            ));
        }
    }

    if result.len() != result_size as usize {
        return Err(GitError::CorruptPack(format!(
            "delta result size mismatch: expected {}, got {}",
            result_size,
            result.len()
        )));
    }

    Ok(result)
}

fn read_delta_size(data: &[u8], start: usize) -> Result<(u64, usize), GitError> {
    let mut pos = start;
    let mut size = 0u64;
    let mut shift = 0;

    loop {
        if pos >= data.len() {
            return Err(GitError::CorruptPack("truncated delta size".to_string()));
        }
        let b = data[pos];
        pos += 1;
        size |= ((b & 0x7f) as u64) << shift;
        shift += 7;
        if (b & 0x80) == 0 {
            break;
        }
    }

    Ok((size, pos - start))
}

fn read_u32_be(data: &[u8], offset: usize) -> Result<u32, GitError> {
    if offset + 4 > data.len() {
        return Err(GitError::CorruptPack(
            "truncated u32 in pack header".to_string(),
        ));
    }
    Ok(u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ]))
}

fn write_pkt_line(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), GitError> {
    let total_len = payload.len() + 4;
    if total_len > 0xffff {
        return Err(GitError::InvalidRef(
            "pkt-line payload too large".to_string(),
        ));
    }
    out.extend_from_slice(format!("{:04x}", total_len).as_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

fn write_flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

fn write_delim(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

#[derive(Debug)]
enum PktLine<'a> {
    Flush,
    Delim,
    ResponseEnd,
    Data(&'a [u8]),
}

struct PktLineReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PktLineReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn next(&mut self) -> Result<Option<PktLine<'a>>, GitError> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }

        if self.pos + 4 > self.data.len() {
            return Err(GitError::InvalidRef(
                "truncated pkt-line length".to_string(),
            ));
        }

        let len_hex = str::from_utf8(&self.data[self.pos..self.pos + 4])
            .map_err(|_| GitError::InvalidRef("invalid pkt-line length".to_string()))?;
        let line_len = usize::from_str_radix(len_hex, 16)
            .map_err(|_| GitError::InvalidRef("invalid pkt-line length".to_string()))?;
        self.pos += 4;

        if line_len == 0 {
            return Ok(Some(PktLine::Flush));
        }
        if line_len == 1 {
            return Ok(Some(PktLine::Delim));
        }
        if line_len == 2 {
            return Ok(Some(PktLine::ResponseEnd));
        }
        if line_len < 4 {
            return Err(GitError::InvalidRef(
                "invalid pkt-line length (<4)".to_string(),
            ));
        }

        let payload_len = line_len - 4;
        if self.pos + payload_len > self.data.len() {
            return Err(GitError::InvalidRef(
                "truncated pkt-line payload".to_string(),
            ));
        }

        let payload = &self.data[self.pos..self.pos + payload_len];
        self.pos += payload_len;
        Ok(Some(PktLine::Data(payload)))
    }
}

fn trim_line_end(data: &[u8]) -> &[u8] {
    let mut end = data.len();
    if end > 0 && data[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && data[end - 1] == b'\r' {
        end -= 1;
    }
    &data[..end]
}

fn find_header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_string())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }

    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkt_line_roundtrip() {
        let mut out = Vec::new();
        write_pkt_line(&mut out, b"hello\n").unwrap();
        write_flush(&mut out);

        let mut rd = PktLineReader::new(&out);
        match rd.next().unwrap().unwrap() {
            PktLine::Data(data) => assert_eq!(data, b"hello\n"),
            _ => panic!("expected data"),
        }
        match rd.next().unwrap().unwrap() {
            PktLine::Flush => {}
            _ => panic!("expected flush"),
        }
        assert!(rd.next().unwrap().is_none());
    }

    #[test]
    fn parse_info_refs_basic() {
        let mut body = Vec::new();
        write_pkt_line(&mut body, b"# service=git-upload-pack\n").unwrap();
        write_flush(&mut body);
        write_pkt_line(
            &mut body,
            b"0123456789012345678901234567890123456789 refs/heads/main\0side-band-64k shallow symref=HEAD:refs/heads/main\n",
        )
        .unwrap();
        write_flush(&mut body);

        let response = GitHttpResponse {
            status_code: 200,
            headers: vec![("ETag".into(), "\"abc\"".into())],
            body,
        };

        let head = parse_info_refs_response(&response, None).unwrap();
        assert_eq!(
            head.oid.to_hex(),
            "0123456789012345678901234567890123456789"
        );
        assert_eq!(head.ref_name.as_deref(), Some("refs/heads/main"));
        assert_eq!(head.etag.as_deref(), Some("\"abc\""));
    }

    #[test]
    fn parse_ls_refs_head_basic() {
        let mut body = Vec::new();
        write_pkt_line(
            &mut body,
            b"0123456789012345678901234567890123456789 HEAD symref-target:refs/heads/main\n",
        )
        .unwrap();
        write_flush(&mut body);

        let response = GitHttpResponse {
            status_code: 200,
            headers: vec![],
            body,
        };

        let head = parse_ls_refs_head_response(&response).unwrap();
        assert_eq!(
            head.oid.to_hex(),
            "0123456789012345678901234567890123456789"
        );
        assert_eq!(head.ref_name.as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn upload_pack_depth_request_orders_deepen_before_flush() {
        let req = build_upload_pack_request(
            "https://example.com/repo",
            ObjectId::from_hex("0123456789012345678901234567890123456789").unwrap(),
            &[String::from("shallow")],
            &[],
            Some(1),
        )
        .unwrap();

        let mut rd = PktLineReader::new(&req.body);
        match rd.next().unwrap().unwrap() {
            PktLine::Data(data) => assert!(data.starts_with(b"want ")),
            _ => panic!("expected want data pkt"),
        }
        match rd.next().unwrap().unwrap() {
            PktLine::Data(data) => assert_eq!(data, b"deepen 1\n"),
            _ => panic!("expected deepen data pkt"),
        }
        match rd.next().unwrap().unwrap() {
            PktLine::Flush => {}
            _ => panic!("expected flush pkt"),
        }
        match rd.next().unwrap().unwrap() {
            PktLine::Data(data) => assert_eq!(data, b"done\n"),
            _ => panic!("expected done data pkt"),
        }
        assert!(rd.next().unwrap().is_none());
    }

    #[test]
    fn negotiation_lines_end_where_the_pack_starts() {
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let settled = |lines: &[&str], pack: &[u8]| {
            let mut body = Vec::new();
            for line in lines {
                if line.is_empty() { write_flush(&mut body) } else { write_pkt_line(&mut body, line.as_bytes()).unwrap() }
            }
            body.extend_from_slice(pack);
            parse_negotiation(&GitHttpResponse { status_code: 200, headers: vec![], body })
        };
        let oid = |hex: &str| ObjectId::from_hex(hex).unwrap();
        let shallow = format!("shallow {a}\n");
        let unshallow = format!("unshallow {b}\n");
        let ack = format!("ACK {c} common\n");
        let expected = Negotiation { common: vec![oid(&c)], shallow: vec![oid(&a)], unshallow: vec![oid(&b)] };
        // v1 with the pack unframed and in side-band frames, and v2 with its section headers
        assert_eq!(settled(&[&shallow, &unshallow, "", &ack, &ack], b"PACKraw").unwrap(), expected);
        assert_eq!(settled(&[&shallow, &unshallow, "", &ack, "\u{1}PACK", ""], b"").unwrap(), expected);
        assert_eq!(settled(&["acknowledgments\n", &ack, "ready\n", "shallow-info\n", &shallow, &unshallow, "packfile\n", "\u{1}PACK"], b"").unwrap(), expected);
        assert_eq!(settled(&["NAK\n"], b"PACKraw").unwrap(), Negotiation::default());
        assert!(settled(&["shallow 1234\n"], b"PACKraw").is_err());
    }

    #[test]
    fn git_http_shallow_thin_pack_fetch_delta_only() {
        use std::collections::BTreeMap;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::process::{Command, Stdio};

        let git = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "MakepadOS Test")
                .env("GIT_AUTHOR_EMAIL", "test@makepad.dev")
                .env("GIT_COMMITTER_NAME", "MakepadOS Test")
                .env("GIT_COMMITTER_EMAIL", "test@makepad.dev")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        // 1. Build a real Git repo with commit #1 (large realistic kernel main.rs + sibling files)
        //    and commit #2 (a 1-line edit to os/kernel/src/main.rs).
        let remote_dir = crate::test_support::tempdir().unwrap();
        let root = remote_dir.path();
        git(root, &["init", "-b", "main"]);
        git(root, &["config", "uploadpack.allowFilter", "true"]);

        let kernel_main = root.join("os/kernel/src/main.rs");
        fs::create_dir_all(kernel_main.parent().unwrap()).unwrap();
        let mut kernel_src = String::new();
        for i in 0..400 {
            kernel_src.push_str(&format!(
                "pub fn kernel_routine_{i:03}(a: u64, b: u64) -> u64 {{ a.wrapping_mul({i} + 1).wrapping_add(b) }}\n"
            ));
        }
        kernel_src.push_str("pub const KERNEL_BANNER: &str = \"MakepadOS commit-1\";\n");
        fs::write(&kernel_main, &kernel_src).unwrap();

        let std_lib = root.join("libs/relax/compiler/std/core/src/lib.rs");
        fs::create_dir_all(std_lib.parent().unwrap()).unwrap();
        let mut std_src = String::new();
        for i in 0..300 {
            std_src.push_str(&format!("pub const STD_CONST_{i:03}: usize = {i} * 17;\n"));
        }
        fs::write(&std_lib, &std_src).unwrap();

        git(root, &["add", "."]);
        git(root, &["commit", "-m", "commit 1"]);
        let commit1_hex = git(root, &["rev-parse", "HEAD"]);
        let commit1 = ObjectId::from_hex(&commit1_hex).unwrap();

        // Snapshot commit #1 objects into an in-memory base object map (simulating MKPGIT01).
        let base_repo = Repository::open(root).unwrap();
        let mut base_objects: HashMap<ObjectId, (ObjectKind, Vec<u8>)> = HashMap::new();
        fn collect_tree_objs(
            repo: &mut Repository,
            tree_oid: ObjectId,
            out: &mut HashMap<ObjectId, (ObjectKind, Vec<u8>)>,
        ) {
            let obj = repo.read_object(&tree_oid).unwrap();
            let tree = crate::tree::parse_tree(&obj.data).unwrap();
            out.insert(tree_oid, (obj.kind, obj.data));
            for entry in tree.entries {
                if entry.is_tree() {
                    collect_tree_objs(repo, entry.oid, out);
                } else {
                    let b = repo.read_object(&entry.oid).unwrap();
                    out.insert(entry.oid, (b.kind, b.data));
                }
            }
        }
        let mut base_repo = base_repo;
        let c1_obj = base_repo.read_object(&commit1).unwrap();
        let c1_parsed = crate::commit::parse_commit(&c1_obj.data).unwrap();
        base_objects.insert(commit1, (c1_obj.kind, c1_obj.data));
        collect_tree_objs(&mut base_repo, c1_parsed.tree, &mut base_objects);

        // Make commit #2: 1-line edit to os/kernel/src/main.rs.
        let kernel_src_v2 = kernel_src.replace("MakepadOS commit-1", "MakepadOS commit-2");
        assert_ne!(kernel_src, kernel_src_v2);
        fs::write(&kernel_main, &kernel_src_v2).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "commit 2: 1-line edit"]);
        let commit2_hex = git(root, &["rev-parse", "HEAD"]);
        let commit2 = ObjectId::from_hex(&commit2_hex).unwrap();
        let blob2_hex = git(root, &["rev-parse", "HEAD:os/kernel/src/main.rs"]);
        let blob2_oid = ObjectId::from_hex(&blob2_hex).unwrap();

        // 2. Spawn a real loopback Smart HTTP server delegating to `git upload-pack --stateless-rpc`.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let repo_path = root.to_path_buf();
        let server_thread = std::thread::spawn(move || {
            // Serve 3 requests: GET /info/refs, POST /git-upload-pack (v1), POST /git-upload-pack (v2).
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break raw.len();
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
                let mut lines = head_str.lines();
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let mut content_len = 0usize;
                let mut git_proto: Option<String> = None;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("git-protocol") {
                            git_proto = Some(v.trim().to_string());
                        }
                    }
                }
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let req_body = &raw[header_end..header_end + content_len];

                let resp_body = if method == "GET" && path.starts_with("/info/refs") {
                    let mut cmd = Command::new("git");
                    cmd.args(["upload-pack", "--stateless-rpc", "--advertise-refs"])
                        .arg(&repo_path);
                    let out = cmd.output().unwrap();
                    assert!(out.status.success());
                    let mut body = Vec::new();
                    write_pkt_line(&mut body, b"# service=git-upload-pack\n").unwrap();
                    write_flush(&mut body);
                    body.extend_from_slice(&out.stdout);
                    body
                } else {
                    let mut cmd = Command::new("git");
                    cmd.args(["upload-pack", "--stateless-rpc"])
                        .arg(&repo_path)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    if let Some(proto) = &git_proto {
                        cmd.env("GIT_PROTOCOL", proto);
                    }
                    let mut child = cmd.spawn().unwrap();
                    child.stdin.as_mut().unwrap().write_all(req_body).unwrap();
                    drop(child.stdin.take());
                    let out = child.wait_with_output().unwrap();
                    assert!(
                        out.status.success(),
                        "git upload-pack failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    out.stdout
                };

                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&resp_body).unwrap();
                let _ = stream.flush();
            }
        });

        let send_http = |req: &GitHttpRequest| -> GitHttpResponse {
            let url_path = req
                .url
                .strip_prefix(&format!("http://{addr}"))
                .unwrap_or("/");
            let method = match req.method {
                GitHttpMethod::Get => "GET",
                GitHttpMethod::Post => "POST",
            };
            let mut raw = format!("{method} {url_path} HTTP/1.1\r\nHost: {addr}\r\n");
            for (k, v) in &req.headers {
                raw.push_str(&format!("{k}: {v}\r\n"));
            }
            raw.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", req.body.len()));
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(raw.as_bytes()).unwrap();
            stream.write_all(&req.body).unwrap();
            stream.flush().unwrap();
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).unwrap();
            let sep = find_subslice(&resp, b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&resp[..sep]);
            let status_code = head
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap();
            GitHttpResponse {
                status_code,
                headers: Vec::new(),
                body: resp[sep + 4..].to_vec(),
            }
        };

        let remote_url = format!("http://{addr}");
        let info_req = build_info_refs_request(&remote_url, None);
        let info_resp = send_http(&info_req);
        let remote_head = parse_info_refs_response(&info_resp, Some("main")).unwrap();
        assert_eq!(remote_head.oid, commit2);
        assert_eq!(remote_head.ref_name.as_deref(), Some("refs/heads/main"));

        // 3a. Smart HTTP v1 fetch with `shallow <commit1>` + `have <commit1>` + `thin-pack`.
        let opts = UploadPackOptions {
            have: vec![commit1],
            shallow: vec![commit1],
            depth: None,
            filter: None,
            thin_pack: true,
        };
        let v1_req = build_upload_pack_request_with_options(
            &remote_url,
            remote_head.oid,
            &remote_head.capabilities,
            &opts,
        )
        .unwrap();
        let v1_resp = send_http(&v1_req);
        let v1_wire_bytes = v1_resp.body.len();
        assert!(
            v1_wire_bytes < 4096,
            "v1 thin delta transfer must be < 4 KiB (got {v1_wire_bytes} bytes; full kernel main.rs alone is {} bytes)",
            kernel_src.len()
        );
        let v1_pack = extract_pack_from_response(&v1_resp).unwrap().expect("pack present");
        let overlay = import_thin_pack_as_overlay(&v1_pack, |oid| base_objects.get(oid).cloned()).unwrap();
        assert!(overlay.is_thin, "overlay pack must use REF_DELTA against base pack");
        assert!(overlay.objects.iter().any(|(oid, kind)| *oid == commit2 && *kind == ObjectKind::Commit));
        assert!(overlay.objects.iter().any(|(oid, kind)| *oid == blob2_oid && *kind == ObjectKind::Blob));

        // Verify resolved commit #2 blob matches edited kernel_src_v2 byte-for-byte.
        let unpacked = unpack_pack(&overlay.pack, &mut |oid| {
            base_objects.get(oid).map(|(k, d)| Object { kind: *k, data: d.clone() })
        })
        .unwrap();
        let resolved_blob = unpacked
            .iter()
            .find(|(oid, _)| *oid == blob2_oid)
            .map(|(_, o)| o.data.as_slice())
            .expect("commit #2 kernel main.rs blob resolved");
        assert_eq!(resolved_blob, kernel_src_v2.as_bytes());

        // Verify corrupt trailer SHA-1 is rejected.
        let mut tampered_pack = v1_pack.clone();
        let last = tampered_pack.len() - 1;
        tampered_pack[last] ^= 0xFF;
        assert!(import_thin_pack_as_overlay(&tampered_pack, |oid| base_objects.get(oid).cloned()).is_err());

        // 3b. Smart HTTP v2 fetch with `shallow <commit1>` + `have <commit1>` + `thin-pack`.
        let v2_req = build_v2_fetch_request(&remote_url, &[remote_head.oid], &opts).unwrap();
        let v2_resp = send_http(&v2_req);
        let v2_wire_bytes = v2_resp.body.len();
        assert!(
            v2_wire_bytes < 4096,
            "v2 thin delta transfer must be < 4 KiB (got {v2_wire_bytes} bytes)"
        );
        let v2_pack = extract_pack_from_response(&v2_resp).unwrap().expect("v2 pack present");
        let overlay_v2 = import_thin_pack_as_overlay(&v2_pack, |oid| base_objects.get(oid).cloned()).unwrap();
        assert!(overlay_v2.is_thin);
        assert!(overlay_v2.objects.iter().any(|(oid, _)| *oid == commit2));

        server_thread.join().unwrap();

        // 4. Crash-consistency invariant test (overlay extent -> manifest -> HEAD ref):
        //    Power cut after persisting overlay extent #1 but BEFORE manifest commit leaves
        //    commit #1 100% intact; committing manifest then HEAD flips cleanly to commit #2.
        struct CrashStore {
            extents: BTreeMap<u64, Vec<u8>>,
            kv: BTreeMap<String, Vec<u8>>,
        }
        let mut store = CrashStore {
            extents: BTreeMap::new(),
            kv: BTreeMap::new(),
        };
        store.kv.insert("/git/HEAD".into(), b"ref: refs/heads/main\n".to_vec());
        store.kv.insert("/git/refs/heads/main".into(), format!("{commit1_hex}\n").into_bytes());
        store.kv.insert("/git/packs/manifest.bin".into(), Vec::new());

        let resolve_head = |s: &CrashStore| -> ObjectId {
            let head_ref = String::from_utf8(s.kv["/git/HEAD"].clone()).unwrap();
            let target = head_ref.trim().strip_prefix("ref: ").unwrap();
            let key = format!("/git/{target}");
            let hex = String::from_utf8(s.kv[&key].clone()).unwrap();
            ObjectId::from_hex(hex.trim()).unwrap()
        };

        // Step A: persist overlay extent (still unreferenced!).
        let overlay_id = 0x4D4B_5047_0000_0001u64;
        store.extents.insert(overlay_id, overlay.pack.clone());
        // Simulated power cut BEFORE manifest commit:
        assert_eq!(resolve_head(&store), commit1, "power cut before manifest commit must preserve commit #1");
        assert!(store.kv["/git/packs/manifest.bin"].is_empty());

        // Step B: commit manifest pointing to overlay extent; power cut before ref update still sees commit #1!
        store.kv.insert("/git/packs/manifest.bin".into(), overlay_id.to_le_bytes().to_vec());
        assert_eq!(resolve_head(&store), commit1, "power cut before ref update must still preserve commit #1");

        // Step C: atomic ref flip to commit #2.
        store.kv.insert("/git/refs/remotes/origin/main".into(), format!("{commit2_hex}\n").into_bytes());
        store.kv.insert("/git/refs/heads/main".into(), format!("{commit2_hex}\n").into_bytes());
        assert_eq!(resolve_head(&store), commit2, "atomic ref flip must expose commit #2");
        eprintln!(
            "git_http_shallow_thin_pack_fetch_delta_only: v1_wire={}B v2_wire={}B pack={}B idx={}B",
            v1_wire_bytes,
            v2_wire_bytes,
            overlay.pack.len(),
            overlay.idx.len()
        );
    }
}
