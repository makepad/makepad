//! Discovery runs on the scheduler worker. Leases use the hub identity so a
//! refresh or an alternate transport address cannot double-book a stream.

use crate::realtime_client::{DIFFUSION_MODEL, MATTE_MODEL};
use makepad_ai_hub::fleet::{self, BoxSnapshot, FleetRoles};
use makepad_ai_hub::protocol::{MODEL_STATE_LOADED, MODEL_STATE_READY};
use makepad_ai_hub::{discovery, hub_order, job, machine};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FxWorkload {
    Diffusion,
    Matte,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModelState {
    Ready,
    Loaded,
}

#[derive(Clone, Debug)]
pub struct GpuNodeInfo {
    pub node_id: String,
    /// Host-private route to the hub.
    pub base_url: String,
    pub host_label: String,
    pub gpu_name: String,
    pub vram_total_mb: u64,
    pub vram_free_mb: u64,
    pub jobs_pending: u64,
    pub admission_open: bool,
    pub latency_ms: u32,
    pub diffusion_state: Option<ModelState>,
    pub matte_state: Option<ModelState>,
}

impl GpuNodeInfo {
    fn state(&self, workload: FxWorkload) -> Option<ModelState> {
        match workload {
            FxWorkload::Diffusion => self.diffusion_state,
            FxWorkload::Matte => self.matte_state,
        }
    }
}

/// Probe all distinct addresses concurrently, then consume results in address
/// priority order. Each probe uses the authenticated hub transport's timeouts.
pub fn probe_gpu_pool() -> Vec<GpuNodeInfo> {
    let mut local: Vec<_> = machine::read_node_entries().into_iter()
        .filter(|(_, entry)| entry.port != 0)
        .map(|(_, entry)| format!("http://127.0.0.1:{}", entry.port))
        .collect();
    local.sort();
    local.dedup();
    let mut remote: Vec<_> = discovery::start_listener().nodes().into_iter().map(|n| n.base_url).collect();
    remote.extend(hub_order::pinned_bases_beside(&remote));
    hub_order::order(&mut remote);
    let mut seen = BTreeSet::new();
    let snapshots = std::thread::scope(|scope| {
        let probes: Vec<_> = local.into_iter().chain(remote)
            .map(|base| base.trim_end_matches('/').to_owned())
            .filter(|base| seen.insert(base.clone()))
            .map(|base| scope.spawn(move || {
                let started = Instant::now();
                let snapshot = job::probe_node(&base).ok()?;
                let latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
                Some((snapshot, latency_ms))
            }))
            .collect();
        probes.into_iter().filter_map(|probe| probe.join().expect("GPU probe panicked")).collect()
    });
    nodes_from_snapshots(snapshots, fleet::fleet_roles())
}

/// Keep the first snapshot of each reachable hub. The caller supplies loopback
/// first and the role policy so inventory and ranking can be tested offline.
pub fn nodes_from_snapshots(snapshots: Vec<(BoxSnapshot, u32)>, roles: &FleetRoles) -> Vec<GpuNodeInfo> {
    let mut seen = BTreeSet::new();
    snapshots.into_iter().filter_map(|(snapshot, latency_ms)| {
        let health = snapshot.health.as_ref()?;
        let node_id = if let Some(id) = health.node_id {
            format!("id:{id}")
        } else if let Some(key) = health.node_key.as_ref().filter(|k| !k.is_empty()) {
            format!("key:{key}")
        } else {
            format!("url:{}", snapshot.base_url)
        };
        if !seen.insert(node_id.clone()) { return None; }
        let state = |id| {
            let model = snapshot.models.iter().find(|m| m.id == id)?;
            if !model.available || !matches!(model.state.as_str(), MODEL_STATE_READY | MODEL_STATE_LOADED)
                || fleet::is_synthetic_backend(&model.backend) || model.backend.ends_with("-oracle")
                || makepad_ai_hub::chat_wire::is_fleet_cli(&model.backend) || !roles.allows(&snapshot.base_url, &model.domain)
                || !fleet::vram_admission_for_model(&snapshot, model).is_hardware_compatible()
            {
                return None;
            }
            Some(if model.state == MODEL_STATE_LOADED || health.models_loaded.contains(&model.id) {
                ModelState::Loaded
            } else {
                ModelState::Ready
            })
        };
        let diffusion_state = state(DIFFUSION_MODEL);
        let matte_state = state(MATTE_MODEL);
        if diffusion_state.is_none() && matte_state.is_none() { return None; }
        Some(GpuNodeInfo {
            node_id,
            host_label: fleet::node_label(&snapshot.base_url),
            gpu_name: health.gpu.clone().unwrap_or_default(),
            vram_total_mb: health.vram_total_mb.unwrap_or_default(),
            vram_free_mb: health.vram_free_mb.unwrap_or_default(),
            jobs_pending: snapshot.jobs_pending(),
            admission_open: snapshot.activity_admission_open(),
            base_url: snapshot.base_url,
            latency_ms,
            diffusion_state,
            matte_state,
        })
    }).collect()
}

/// FPS measurements are keyed by node identity. Prefer fast, large cards
/// for diffusion and leave diffusion residents and large cards free for it
/// when assigning equally warm matte candidates.
pub fn rank_candidates<'a>(
    nodes: &'a [GpuNodeInfo],
    leased: &BTreeSet<String>,
    measured_fps: &BTreeMap<String, f32>,
    workload: FxWorkload,
) -> Vec<&'a GpuNodeInfo> {
    let mut eligible: Vec<_> = nodes.iter().filter(|n| {
        n.admission_open && n.jobs_pending == 0 && !leased.contains(&n.node_id) && n.state(workload).is_some()
    }).collect();
    let fps = |n: &GpuNodeInfo| measured_fps.get(&n.node_id).copied().filter(|v| v.is_finite() && *v > 0.0).unwrap_or_default();
    eligible.sort_by(|a, b| {
        b.state(workload).cmp(&a.state(workload))
            .then_with(|| match workload {
                FxWorkload::Diffusion => fps(b).total_cmp(&fps(a))
                    .then_with(|| b.vram_total_mb.cmp(&a.vram_total_mb)),
                FxWorkload::Matte => (a.diffusion_state == Some(ModelState::Loaded))
                    .cmp(&(b.diffusion_state == Some(ModelState::Loaded)))
                    .then_with(|| a.vram_total_mb.cmp(&b.vram_total_mb)),
            })
            .then_with(|| a.latency_ms.cmp(&b.latency_ms))
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    eligible
}

/// Shared by the scheduler's streams. A fresh inventory never resets active leases.
#[derive(Clone, Default)]
pub struct GpuLeasePool {
    leased: Arc<Mutex<BTreeSet<String>>>,
}

impl GpuLeasePool {
    pub fn leased(&self) -> BTreeSet<String> {
        self.leased.lock().unwrap().clone()
    }

    /// Atomically reserve a ranked candidate. Dropping the guard after a busy
    /// reply, failed open, or finished stream makes the slot available again.
    pub fn try_acquire(&self, node: &GpuNodeInfo) -> Option<GpuLease> {
        self.leased.lock().unwrap().insert(node.node_id.clone())
            .then(|| GpuLease { node_id: node.node_id.clone(), pool: self.clone() })
    }
}

#[must_use]
pub struct GpuLease {
    node_id: String,
    pool: GpuLeasePool,
}

impl GpuLease {
    pub fn node_id(&self) -> &str { &self.node_id }
}

impl Drop for GpuLease {
    fn drop(&mut self) {
        self.pool.leased.lock().unwrap().remove(&self.node_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_hub::protocol::{HealthJson, ModelInfoJson};
    use makepad_widgets_core::makepad_micro_serde::DeJson;

    fn snapshot(base: &str, id: u64, gib: u64) -> BoxSnapshot {
        let mut health = HealthJson::deserialize_json(r#"{"service":"hub","version":"1","models_loaded":[]}"#).unwrap();
        health.node_id = Some(id);
        health.vram_total_mb = Some(gib * 1024);
        let mut edit = ModelInfoJson::deserialize_json(r#"{"id":"flux2-klein-4b","domain":"edit","backend":"flux","available":true,"gated":false,"state":"ready"}"#).unwrap();
        edit.vram_gb = Some(16.0);
        let matte = ModelInfoJson { id: MATTE_MODEL.into(), domain: "matte".into(), backend: "matte".into(), vram_gb: Some(2.0), ..edit.clone() };
        BoxSnapshot { base_url: base.into(), health: Some(health), models: vec![edit, matte] }
    }

    #[test]
    fn pool_rank_assigns_two_diffusion_streams_to_two_distinct_gpus() {
        let mut nodes = nodes_from_snapshots(vec![
            (snapshot("https://192.0.2.1:8123", 1, 24), 1),
            (snapshot("https://192.0.2.2:8123", 2, 32), 2),
            (snapshot("https://192.0.2.3:8123", 3, 12), 3),
        ], &FleetRoles::default());
        let pool = GpuLeasePool::default();
        let lease = |workload| {
            rank_candidates(&nodes, &pool.leased(), &BTreeMap::new(), workload)
                .into_iter().find_map(|node| pool.try_acquire(node))
        };
        let matte = lease(FxWorkload::Matte).unwrap();
        assert_eq!(matte.node_id(), "id:3", "matte leaves both larger cards free");
        let first = lease(FxWorkload::Diffusion).unwrap();
        let second = lease(FxWorkload::Diffusion).unwrap();
        assert_eq!((first.node_id(), second.node_id()), ("id:2", "id:1"));
        assert!(pool.try_acquire(&nodes[1]).is_none(), "a stale ranking cannot double-book");
        assert!(lease(FxWorkload::Diffusion).is_none());
        drop(first);
        assert_eq!(lease(FxWorkload::Diffusion).unwrap().node_id(), "id:2");
        drop((second, matte));

        let fps = BTreeMap::from([(nodes[0].node_id.clone(), 5.0)]);
        let first_id = |nodes: &[GpuNodeInfo], workload| {
            rank_candidates(nodes, &pool.leased(), &fps, workload)[0].node_id.clone()
        };
        assert_eq!(first_id(&nodes, FxWorkload::Diffusion), "id:1", "FPS precedes VRAM");
        nodes[1].diffusion_state = Some(ModelState::Loaded);
        assert_eq!(first_id(&nodes, FxWorkload::Diffusion), "id:2", "residency precedes FPS");
        nodes[2].admission_open = false;
        nodes[0].jobs_pending = 1;
        assert_eq!(first_id(&nodes, FxWorkload::Matte), "id:2", "busy and closed candidates are excluded");
        nodes[0].jobs_pending = 0;
        nodes[0].vram_total_mb = 48 * 1024;
        assert_eq!(first_id(&nodes, FxWorkload::Matte), "id:1", "preserve a diffusion resident before packing by size");
    }

    #[test]
    fn pool_dedupes_loopback_and_lan_and_strips_absent_models() {
        let mut local = snapshot("http://127.0.0.1:8123", 1, 32);
        local.models[0].state = "absent".into();
        local.health.as_mut().unwrap().models_loaded.push(MATTE_MODEL.into());
        let lan = snapshot("https://192.0.2.1:8123", 1, 32);
        let roles = FleetRoles::parse("127.0.0.1=matte;192.0.2.1=edit");
        let nodes = nodes_from_snapshots(vec![(local.clone(), 3), (lan.clone(), 1)], &roles);
        assert_eq!(nodes.len(), 1);
        assert_eq!((&nodes[0].base_url, nodes[0].latency_ms), (&local.base_url, 3));
        assert_eq!((nodes[0].diffusion_state, nodes[0].matte_state), (None, Some(ModelState::Loaded)));
        assert_eq!(nodes_from_snapshots(vec![(lan, 0)], &roles)[0].matte_state, None);
        for backend in ["testpattern", "matte-oracle", "claude-cli", "codex-cli"] {
            local.models[1].backend = backend.into();
            assert!(nodes_from_snapshots(vec![(local.clone(), 0)], &FleetRoles::default()).is_empty(),
                "neither an absent model nor {backend} offers a GPU");
        }
    }
}
