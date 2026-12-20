//! Asymmetric layer-weighted pipeline parallelism planner for heterogeneous
//! GPU clusters connected over 2.5 GbE.
//!
//! Uses a two-pass exact dynamic program over contiguous layer ranges:
//! 1. Pass 1 computes the globally optimal minimax utilization `T* = min max_i (w_i / budget_i)`
//!    (equivalently maximizing the worst-case fractional VRAM headroom across all nodes).
//! 2. Pass 2 minimizes utilization variance (`sum_i (w_i / budget_i)^2`) subject to `u_i <= T*`
//!    so every card receives a smooth, proportional share of layers without silent OOM.
//!
//! [`plan_max_min_free`] runs the same passes on absolute headroom (`budget_i - w_i`) and
//! searches every distinct node order, so a large node may take an interior stage.

use crate::pipeline::PipelineError;
use std::collections::BTreeMap;
use std::net::SocketAddr;

/// Contiguous transformer layer slice owned by a single pipeline stage.
/// Layer indices use half-open Rust range semantics `[start_layer, end_layer)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineStageRange {
    pub stage_idx: u16,
    pub total_stages: u16,
    pub start_layer: u32,
    pub end_layer: u32,
    pub has_embed: bool,
    pub has_head: bool,
}

impl PipelineStageRange {
    #[inline]
    pub const fn layer_count(&self) -> u32 {
        self.end_layer.saturating_sub(self.start_layer)
    }

    #[inline]
    pub const fn contains_layer(&self, layer: u32) -> bool {
        layer >= self.start_layer && layer < self.end_layer
    }

    #[inline]
    pub const fn is_first(&self) -> bool {
        self.stage_idx == 0
    }

    #[inline]
    pub const fn is_last(&self) -> bool {
        self.total_stages > 0 && self.stage_idx + 1 == self.total_stages
    }
}

/// Hardware VRAM budget specification for one node in a heterogeneous cluster.
#[derive(Clone, Debug, PartialEq)]
pub struct ClusterNodeSpec {
    pub id: String,
    pub addr: SocketAddr,
    pub total_vram_gb: f64,
    pub kv_reserve_gb: f64,
    pub workspace_gb: f64,
    pub weight_budget_gb_override: Option<f64>,
    /// Available host page cache. None indicates unreported capacity.
    pub host_ram_gb: Option<f64>,
}

impl ClusterNodeSpec {
    pub fn new(
        id: impl Into<String>,
        addr: SocketAddr,
        total_vram_gb: f64,
        kv_reserve_gb: f64,
        workspace_gb: f64,
    ) -> Self {
        Self {
            id: id.into(),
            addr,
            total_vram_gb,
            kv_reserve_gb,
            workspace_gb,
            weight_budget_gb_override: None,
            host_ram_gb: None,
        }
    }

    /// Maximum weight memory (GB) permitted on this node after reserving KV and workspace.
    pub fn usable_weight_budget_gb(&self) -> f64 {
        if let Some(override_gb) = self.weight_budget_gb_override {
            override_gb.max(0.0).min(self.total_vram_gb.max(0.0))
        } else {
            (self.total_vram_gb - self.kv_reserve_gb - self.workspace_gb).max(0.0)
        }
    }
}

/// A large mmap table requiring a dedicated host page cache.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerHostTableSpec {
    pub layer: u32,
    pub table_gb: f64,
    pub min_host_ram_gb: f64,
}

/// Per-layer weight cost model supporting both uniform architectures and mixed
/// dense + sparse MoE layer schedules.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelLayerCostSpec {
    pub total_layers: u32,
    pub embed_gb: f64,
    pub head_gb: f64,
    pub per_layer_gb: Vec<f64>,
    /// Heavy tables are excluded from VRAM and must occupy separate nodes.
    pub host_tables: Vec<LayerHostTableSpec>,
    /// The decoder entry must share a stage with the final encoder layer.
    pub decoder_start_layer: Option<u32>,
}

impl ModelLayerCostSpec {
    /// Build a model spec with identical weight cost per transformer layer.
    pub fn uniform(total_layers: u32, embed_gb: f64, head_gb: f64, layer_gb: f64) -> Self {
        Self {
            total_layers,
            embed_gb,
            head_gb,
            per_layer_gb: vec![layer_gb; total_layers as usize],
            host_tables: Vec::new(),
            decoder_start_layer: None,
        }
    }

    /// Build a mixed dense-prefix + MoE-body layer cost model.
    pub fn dense_and_moe(
        dense_layers: u32,
        moe_layers: u32,
        embed_gb: f64,
        head_gb: f64,
        dense_layer_gb: f64,
        moe_layer_gb: f64,
    ) -> Self {
        let total_layers = dense_layers + moe_layers;
        let mut per_layer_gb = Vec::with_capacity(total_layers as usize);
        per_layer_gb.extend(std::iter::repeat(dense_layer_gb).take(dense_layers as usize));
        per_layer_gb.extend(std::iter::repeat(moe_layer_gb).take(moe_layers as usize));
        Self {
            total_layers,
            embed_gb,
            head_gb,
            per_layer_gb,
            host_tables: Vec::new(),
            decoder_start_layer: None,
        }
    }

    /// Preset for `MiniMax-M3` `IQ4_XS`: 60 layers (3 dense + 57 MoE), ~200 GB total weights.
    /// Sized to fit 100% VRAM-resident on a heterogeneous 248 GB cluster with ~48 GB headroom.
    pub fn minimax_m3_iq4_xs() -> Self {
        Self::dense_and_moe(3, 57, 3.0, 4.0, 1.20, 3.32)
    }

    /// Preset for `MiniMax-M3` `IQ3_S`: 60 layers (3 dense + 57 MoE), ~154 GB total weights.
    /// Sized to fit 100% VRAM-resident on a heterogeneous 200 GB cluster with ~46 GB headroom.
    pub fn minimax_m3_iq3_s() -> Self {
        Self::dense_and_moe(3, 57, 2.0, 1.95, 0.95, 2.55)
    }

    /// DeepSeek V4.1 Flash UD-IQ2_M, approximately 195.2 GB on device.
    pub fn deepseek_v41_ud_iq2_m() -> Self {
        Self::deepseek_v41(1.2, 4.82, 67.6)
    }

    /// DeepSeek V4.1 Flash IQ3_XXS, approximately 215.6 GB on device.
    pub fn deepseek_v41_iq3_xxs() -> Self {
        Self::deepseek_v41(0.8, 5.35, 80.6)
    }

    fn deepseek_v41(endpoint_gb: f64, layer_gb: f64, table_gb: f64) -> Self {
        let mut model = Self::uniform(40, endpoint_gb, endpoint_gb, layer_gb);
        model.decoder_start_layer = Some(20);
        model.host_tables = super::engram::ENGRAM_LAYERS.into_iter().map(|layer| LayerHostTableSpec {
            layer,
            table_gb,
            min_host_ram_gb: table_gb * 2.0 / 3.0,
        }).collect();
        model
    }

    /// NemoChonk Nano GGUF `MXFP4`: lossless `MXFP4` experts, `Q8_0` dense weights (GiB).
    pub fn nemochonk_nano_mxfp4() -> Self {
        Self::nemochonk(&NEMOCHONK_NANO, MXFP4_BPW, MXFP4_BPW)
    }

    /// NemoChonk Flash GGUF `Q2_K`: `MXFP4` up and `Q2_K` down experts, `Q8_0` dense weights (GiB).
    pub fn nemochonk_flash_q2k() -> Self {
        Self::nemochonk(&NEMOCHONK_FLASH, MXFP4_BPW, Q2_K_BPW)
    }

    /// NemoChonk Flash GGUF `MXFP4`: lossless `MXFP4` experts, `Q8_0` dense weights (GiB).
    pub fn nemochonk_flash_mxfp4() -> Self {
        Self::nemochonk(&NEMOCHONK_FLASH, MXFP4_BPW, MXFP4_BPW)
    }

    /// Per-block GGUF bytes from the trunk's tensor shapes. Matrices are `Q8_0`
    /// except routed experts; the router, conv taps and vectors are F32 and
    /// the indexer head weights BF16.
    fn nemochonk(s: &NemoChonkShape, up_bpw: f64, down_bpw: f64) -> Self {
        const EXPERTS: f64 = 512.0;
        const VOCAB: f64 = 262_144.0;
        const GIB: f64 = (1u64 << 30) as f64;
        let d = s.d_model;
        // Residual sublayer: RMS norm plus the 3-stream read, mix and write weights.
        let sublayer = 4.0 * (d + 15.0);
        // Gated DeltaProduct, r = 3: q, k and v per step, gate, beta, alpha, output.
        let (q, inner) = (128.0 * s.gdp_heads, 64.0 * s.gdp_heads);
        let gdp = Q8_0_BPW * (d * (4.0 * q + 4.0 * inner + 4.0 * s.gdp_heads) + inner * d)
            + 4.0 * (4.0 * (4.0 * q + 3.0 * inner) + 2.0 * s.gdp_heads + inner);
        // Sparse MQA at head dimension 256 with a 128-wide indexer.
        let dsa = Q8_0_BPW * (d * (256.0 * s.attn_heads + 640.0 + 128.0 * s.index_heads)
            + 256.0 * s.attn_heads * d) + 2.0 * d * s.index_heads + 4.0 * (256.0 + 2.0 * d);
        let dense = sublayer + Q8_0_BPW * 2.0 * d * s.dense_ff;
        let moe = sublayer + (up_bpw + down_bpw) * s.latent * s.expert_ff * EXPERTS
            + 4.0 * (d * EXPERTS + EXPERTS + d + s.latent + 3.0)
            + Q8_0_BPW * 2.0 * d * (s.latent + s.expert_ff);
        let per_layer_gb = (0..s.blocks).map(|i| {
            let mixer = sublayer + if s.sparse.contains(&i) { dsa } else { gdp };
            let ffn = if i < 2 || i + 2 >= s.blocks {
                dense
            } else if s.sparse.contains(&(i + 1)) {
                0.0
            } else {
                moe
            };
            (mixer + ffn) / GIB
        }).collect();
        let embed = Q8_0_BPW * d * VOCAB;
        Self {
            total_layers: s.blocks,
            embed_gb: embed / GIB,
            head_gb: (embed + 4.0 * (d + 3.0)) / GIB,
            per_layer_gb,
            host_tables: Vec::new(),
            decoder_start_layer: None,
        }
    }

    /// Mapped table footprint for this layer, in decimal bytes.
    pub fn layer_host_ram_bytes(&self, layer: u32) -> u64 {
        self.host_tables.iter().find(|table| table.layer == layer)
            .map_or(0, |table| (table.table_gb * 1e9).round() as u64)
    }

    /// Total weight footprint (GB) across embed, all layers, and output head.
    pub fn total_weight_gb(&self) -> f64 {
        self.embed_gb + self.head_gb + self.per_layer_gb.iter().sum::<f64>()
    }
}

/// GGUF bytes per weight.
const Q8_0_BPW: f64 = 34.0 / 32.0;
const MXFP4_BPW: f64 = 17.0 / 32.0;
const Q2_K_BPW: f64 = 84.0 / 256.0;

/// NemoChonk trunk dimensions. The first and last two blocks carry the dense
/// FFN, a GDP-only block precedes each sparse attention block, and every
/// other block pairs GDP with the latent MoE.
struct NemoChonkShape {
    blocks: u32,
    d_model: f64,
    attn_heads: f64,
    index_heads: f64,
    gdp_heads: f64,
    dense_ff: f64,
    expert_ff: f64,
    latent: f64,
    sparse: &'static [u32],
}

const NEMOCHONK_NANO: NemoChonkShape = NemoChonkShape {
    blocks: 40, d_model: 3072.0, attn_heads: 16.0, index_heads: 4.0, gdp_heads: 24.0,
    dense_ff: 12288.0, expert_ff: 4096.0, latent: 768.0, sparse: &[3, 7, 12, 17, 22, 27, 32, 36],
};

const NEMOCHONK_FLASH: NemoChonkShape = NemoChonkShape {
    blocks: 52, d_model: 5632.0, attn_heads: 32.0, index_heads: 8.0, gdp_heads: 40.0,
    dense_ff: 22528.0, expert_ff: 7168.0, latent: 1536.0,
    sparse: &[3, 7, 11, 15, 19, 23, 27, 32, 36, 40, 44, 48],
};

/// Policy for placing the embedding table and output LM head across stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadPlacementPolicy {
    /// Prefer splitting embed (stage 0) and head (last stage) when balanced; automatically
    /// co-locate embed + head on stage 0 (largest-VRAM node) if the tail node cannot fit
    /// the head or would be severely squeezed relative to co-location.
    Auto,
    /// Place `embed` on stage 0 and `head` on the last stage (both on stage 0 if single-stage).
    SplitEnds,
    /// Place both `embed` and `head` on stage 0 (ring return from final stage back to stage 0).
    CoLocatedOnStage0,
}

/// Optional tuning controls for [`plan_asymmetric_pp_with_options`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlannerOptions {
    pub head_policy: HeadPlacementPolicy,
    /// When true (default), prefer descending usable VRAM budget. When false,
    /// preserve the caller's order unless host table reordering is enabled explicitly.
    pub sort_largest_first: bool,
}

/// Host table placement controls, keeping existing PlannerOptions literals valid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostTablePlannerOptions {
    pub base: PlannerOptions,
    pub allow_host_table_reordering: bool,
    pub max_host_oversub_ratio: f64,
}

impl PlannerOptions {
    /// Permit a different stage order when the preferred order cannot fit all tables.
    pub fn allow_host_table_reordering(self, allow: bool) -> HostTablePlannerOptions {
        HostTablePlannerOptions {
            base: self,
            allow_host_table_reordering: allow,
            max_host_oversub_ratio: 1.5,
        }
    }
}

impl From<PlannerOptions> for HostTablePlannerOptions {
    fn from(options: PlannerOptions) -> Self {
        options.allow_host_table_reordering(options.sort_largest_first)
    }
}

impl Default for PlannerOptions {
    fn default() -> Self {
        Self {
            head_policy: HeadPlacementPolicy::Auto,
            sort_largest_first: true,
        }
    }
}

/// Planned stage assignment binding one cluster node to its contiguous layer range.
#[derive(Clone, Debug, PartialEq)]
pub struct StageAssignment {
    pub node_id: String,
    pub addr: SocketAddr,
    pub range: PipelineStageRange,
    pub weight_gb: f64,
    pub usable_budget_gb: f64,
    pub total_vram_gb: f64,
    pub free_vram_gb: f64,
    pub budget_utilization: f64,
}

impl StageAssignment {
    #[inline]
    pub fn budget_headroom_gb(&self) -> f64 {
        (self.usable_budget_gb - self.weight_gb).max(0.0)
    }
}

/// Plan an asymmetric layer-weighted pipeline across heterogeneous nodes, maximizing
/// relative headroom balance while strictly enforcing every node's usable VRAM budget.
pub fn plan_asymmetric_pp(
    nodes: &[ClusterNodeSpec],
    model: &ModelLayerCostSpec,
) -> Result<Vec<StageAssignment>, PipelineError> {
    plan_asymmetric_pp_with_options(nodes, model, PlannerOptions::default())
}

/// Plan an asymmetric layer-weighted pipeline with explicit [`PlannerOptions`].
pub fn plan_asymmetric_pp_with_options(
    nodes: &[ClusterNodeSpec],
    model: &ModelLayerCostSpec,
    options: impl Into<HostTablePlannerOptions>,
) -> Result<Vec<StageAssignment>, PipelineError> {
    plan(nodes, model, options.into(), Objective::Utilization)
}

/// Plan the node order and contiguous split that maximize the smallest weight
/// headroom (`usable budget - weight`, in GB), then spread the remaining
/// headroom as evenly as possible. Every distinct node order is searched, so a
/// large node takes an interior stage when the end stages would otherwise
/// squeeze a smaller card. Nodes with equal budgets and host tables are
/// interchangeable, so the search visits `prod(count + 1)` node subsets over
/// the budget classes rather than every permutation.
pub fn plan_max_min_free(
    nodes: &[ClusterNodeSpec],
    model: &ModelLayerCostSpec,
    head_policy: HeadPlacementPolicy,
) -> Result<Vec<StageAssignment>, PipelineError> {
    let options = PlannerOptions { head_policy, sort_largest_first: false };
    plan(nodes, model, options.allow_host_table_reordering(true), Objective::Headroom)
}

/// Stage cost minimized by the first DP pass; it grows with the stage weight.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Objective {
    /// `weight / budget`: the most utilized card, in the caller's node order
    /// unless host tables force another.
    Utilization,
    /// `weight - budget`: the smallest absolute headroom, over every node order.
    Headroom,
}

impl Objective {
    fn metric(self, weight_gb: f64, budget_gb: f64) -> f64 {
        match self {
            Self::Utilization if budget_gb > 0.0 => weight_gb / budget_gb,
            Self::Utilization => 0.0,
            Self::Headroom => weight_gb - budget_gb,
        }
    }

    /// Improvement co-location must bring over split ends: eight utilization
    /// points, or the same share of the smallest budget.
    fn colocate_margin(self, nodes: &[&ClusterNodeSpec]) -> f64 {
        match self {
            Self::Utilization => 0.08,
            Self::Headroom => 0.08 * nodes.iter()
                .map(|n| n.usable_weight_budget_gb())
                .fold(f64::INFINITY, f64::min),
        }
    }
}

fn plan(
    nodes: &[ClusterNodeSpec],
    model: &ModelLayerCostSpec,
    options: HostTablePlannerOptions,
    objective: Objective,
) -> Result<Vec<StageAssignment>, PipelineError> {
    validate_inputs(nodes, model)?;
    let ratio = options.max_host_oversub_ratio;
    if !ratio.is_finite() || ratio <= 0.0 {
        return Err(PipelineError::InvalidCluster(
            "max_host_oversub_ratio must be finite and positive".into(),
        ));
    }

    let mut ordered: Vec<&ClusterNodeSpec> = nodes.iter().collect();
    if options.base.sort_largest_first {
        // Stable descending sort by usable weight budget, then total VRAM.
        ordered.sort_by(|a, b| {
            b.usable_weight_budget_gb()
                .total_cmp(&a.usable_weight_budget_gb())
                .then_with(|| b.total_vram_gb.total_cmp(&a.total_vram_gb))
        });
    }

    let required_gb = model.total_weight_gb();
    let available_gb: f64 = ordered.iter().map(|n| n.usable_weight_budget_gb()).sum();
    if available_gb + 1e-9 < required_gb {
        return Err(PipelineError::InsufficientVram {
            required_gb,
            available_gb,
            detail: format!(
                "cluster usable weight budget {:.2} GB < required model weight {:.2} GB",
                available_gb, required_gb
            ),
        });
    }

    let mut prefix = Vec::with_capacity(model.per_layer_gb.len() + 1);
    prefix.push(0.0f64);
    for &cost in &model.per_layer_gb {
        prefix.push(prefix.last().copied().unwrap_or(0.0) + cost);
    }

    // Reject impossible host inventories before considering permutations.
    let mut tables: Vec<_> = model.host_tables.iter().map(|table| {
        (table.layer as usize, table.min_host_ram_gb.max(table.table_gb / ratio))
    }).collect();
    if !tables.is_empty() {
        let mut capacities: Vec<_> = nodes.iter().filter_map(|n| n.host_ram_gb).collect();
        capacities.sort_by(f64::total_cmp);
        tables.sort_by(|a, b| b.1.total_cmp(&a.1));
        for &(layer, required) in &tables {
            if !capacities.pop().is_some_and(|ram| ram >= required) {
                return Err(PipelineError::InvalidCluster(format!(
                    "layer {layer} needs a distinct host with at least {required:.2} GB RAM"
                )));
            }
        }
        tables.sort_by_key(|&(layer, _)| layer);
    }

    // Both passes need the same upper bound on the exclusive end of every
    // possible slice. A slice can include its first table only if it fits.
    let mut end_limits = Vec::new();
    for node in &ordered {
        let mut ends = vec![model.total_layers as usize; prefix.len()];
        let mut next = model.total_layers as usize;
        for &(layer, required) in tables.iter().rev() {
            let fits = node.host_ram_gb.is_some_and(|ram| ram >= required);
            ends[..=layer].fill(if fits { next } else { layer });
            next = layer;
        }
        end_limits.push(ends);
    }

    let solve = |colocate| {
        let run = |reorder| {
            solve_dp(&ordered, model, &prefix, &end_limits, colocate, reorder, objective)
        };
        match objective {
            Objective::Headroom => run(true),
            Objective::Utilization => run(false).or_else(|| {
                if options.allow_host_table_reordering && !tables.is_empty() {
                    run(true)
                } else {
                    None
                }
            }),
        }
    };
    let result = match options.base.head_policy {
        HeadPlacementPolicy::SplitEnds => solve(false),
        HeadPlacementPolicy::CoLocatedOnStage0 => solve(true),
        HeadPlacementPolicy::Auto => {
            let split = solve(false);
            if ordered.len() == 1 {
                split
            } else {
                let colocated = solve(true);
                match (split, colocated) {
                    (Some((split_max_u, split_plan)), Some((coloc_max_u, coloc_plan))) => {
                        // Prefer SplitEnds (no return-head hop needed on stage 0) unless
                        // co-locating clearly improves the worst card.
                        if coloc_max_u + objective.colocate_margin(&ordered) < split_max_u {
                            Some((coloc_max_u, coloc_plan))
                        } else {
                            Some((split_max_u, split_plan))
                        }
                    }
                    (Some(s), None) => Some(s),
                    (None, Some(c)) => Some(c),
                    (None, None) => None,
                }
            }
        }
    };

    match result {
        Some((_, assignments)) => Ok(assignments),
        None if !tables.is_empty() => Err(PipelineError::InvalidCluster(format!(
            "no contiguous placement fits VRAM, decoder boundary and {} distinct host table owners (max oversubscription {ratio})",
            tables.len()
        ))),
        None => Err(PipelineError::InsufficientVram {
            required_gb,
            available_gb,
            detail: format!(
                "unable to pack {} discrete layers ({:.2} GB) into {} nodes ({:.2} GB total budget) without exceeding per-node VRAM limits",
                model.total_layers,
                required_gb,
                ordered.len(),
                available_gb
            ),
        }),
    }
}

fn validate_inputs(
    nodes: &[ClusterNodeSpec],
    model: &ModelLayerCostSpec,
) -> Result<(), PipelineError> {
    if nodes.is_empty() {
        return Err(PipelineError::InvalidCluster(
            "cluster must contain at least one node".into(),
        ));
    }
    if nodes.len() > u16::MAX as usize {
        return Err(PipelineError::InvalidCluster(
            "cluster exceeds u16::MAX pipeline stages".into(),
        ));
    }
    let mut host_ids = std::collections::BTreeSet::new();
    for node in nodes {
        if !model.host_tables.is_empty() && !host_ids.insert(&node.id) {
            return Err(PipelineError::InvalidCluster(format!(
                "duplicate host table node '{}'", node.id
            )));
        }
        if node.host_ram_gb.is_some_and(|gb| !gb.is_finite() || gb < 0.0) {
            return Err(PipelineError::InvalidCluster(format!(
                "node '{}' has invalid host_ram_gb", node.id
            )));
        }
        if !node.total_vram_gb.is_finite() || node.total_vram_gb <= 0.0 {
            return Err(PipelineError::InvalidCluster(format!(
                "node '{}' has invalid total_vram_gb {}",
                node.id, node.total_vram_gb
            )));
        }
        if !node.kv_reserve_gb.is_finite() || node.kv_reserve_gb < 0.0 {
            return Err(PipelineError::InvalidCluster(format!(
                "node '{}' has invalid kv_reserve_gb {}",
                node.id, node.kv_reserve_gb
            )));
        }
        if !node.workspace_gb.is_finite() || node.workspace_gb < 0.0 {
            return Err(PipelineError::InvalidCluster(format!(
                "node '{}' has invalid workspace_gb {}",
                node.id, node.workspace_gb
            )));
        }
        if let Some(ov) = node.weight_budget_gb_override {
            if !ov.is_finite() || ov < 0.0 {
                return Err(PipelineError::InvalidCluster(format!(
                    "node '{}' has invalid weight_budget_gb_override {}",
                    node.id, ov
                )));
            }
        }
    }
    if model.total_layers == 0 {
        return Err(PipelineError::InvalidModelSpec(
            "model must have at least one layer".into(),
        ));
    }
    if model.decoder_start_layer.is_some_and(|layer| layer == 0 || layer >= model.total_layers) {
        return Err(PipelineError::InvalidModelSpec(
            "decoder_start_layer must follow an encoder layer and precede the model end".into(),
        ));
    }
    let mut table_layers = std::collections::BTreeSet::new();
    for table in &model.host_tables {
        if table.layer >= model.total_layers || !table_layers.insert(table.layer)
            || !table.table_gb.is_finite() || table.table_gb <= 0.0
            || !table.min_host_ram_gb.is_finite() || table.min_host_ram_gb < 0.0
        {
            return Err(PipelineError::InvalidModelSpec(format!(
                "invalid or duplicate host table at layer {}", table.layer
            )));
        }
    }
    if model.per_layer_gb.len() != model.total_layers as usize {
        return Err(PipelineError::InvalidModelSpec(format!(
            "per_layer_gb length {} != total_layers {}",
            model.per_layer_gb.len(),
            model.total_layers
        )));
    }
    if !model.embed_gb.is_finite()
        || model.embed_gb < 0.0
        || !model.head_gb.is_finite()
        || model.head_gb < 0.0
    {
        return Err(PipelineError::InvalidModelSpec(
            "embed_gb and head_gb must be finite and non-negative".into(),
        ));
    }
    for (idx, &cost) in model.per_layer_gb.iter().enumerate() {
        if !cost.is_finite() || cost < 0.0 {
            return Err(PipelineError::InvalidModelSpec(format!(
                "layer {} has invalid weight cost {}",
                idx, cost
            )));
        }
    }
    Ok(())
}

/// Two-pass exact DP finding the globally optimal contiguous layer split for a
/// fixed embed/head placement (`colocate_head_on_stage0`).
/// Returns `Some((max_metric, assignments))` or `None` if infeasible.
fn solve_dp(
    nodes: &[&ClusterNodeSpec],
    model: &ModelLayerCostSpec,
    prefix: &[f64],
    end_limits: &[Vec<usize>],
    colocate_head_on_stage0: bool,
    reorder: bool,
    objective: Objective,
) -> Option<(f64, Vec<StageAssignment>)> {
    let s = nodes.len();
    let l = model.total_layers as usize;
    let budgets: Vec<f64> = nodes.iter().map(|n| n.usable_weight_budget_gb()).collect();

    // A fixed order has one state per stage. On a host placement conflict,
    // merge all permutations with the same unused nodes into one DP state.
    struct Choice {
        stage: usize,
        from: usize,
        to: usize,
        node: usize,
    }
    let mut choices = Vec::new();
    let mut last = 0;
    if reorder {
        let mut states = BTreeMap::from([((0..s).collect::<Vec<_>>(), 0)]);
        for stage in 0..s {
            let mut next = BTreeMap::new();
            for (unused, from) in states {
                for (idx, &node) in unused.iter().enumerate() {
                    // Equivalent owners can always be used in stable input order.
                    if unused[..idx].iter().any(|&other| {
                        budgets[other] == budgets[node] && end_limits[other] == end_limits[node]
                    }) {
                        continue;
                    }
                    let mut rest = unused.clone();
                    rest.remove(idx);
                    let to = *next.entry(rest).or_insert_with(|| {
                        last += 1;
                        last
                    });
                    choices.push(Choice { stage, from, to, node });
                }
            }
            states = next;
        }
    } else {
        for stage in 0..s {
            choices.push(Choice { stage, from: stage, to: stage + 1, node: stage });
        }
        last = s;
    }

    let stage_fixed_gb = |stage: usize| -> (bool, bool, f64) {
        let has_embed = stage == 0;
        let has_head = if s == 1 || colocate_head_on_stage0 {
            stage == 0
        } else {
            stage + 1 == s
        };
        let mut fixed = 0.0;
        if has_embed {
            fixed += model.embed_gb;
        }
        if has_head {
            fixed += model.head_gb;
        }
        (has_embed, has_head, fixed)
    };

    // Enforce >= 1 layer per stage when there are at least as many layers as stages,
    // preventing degenerate 0-layer pass-through hops unless a head-only stage is unavoidable.
    let min_layers_per_stage = |strict_non_empty: bool, stage: usize| -> usize {
        if strict_non_empty && l >= s {
            1
        } else {
            let (has_embed, has_head, _) = stage_fixed_gb(stage);
            if has_embed || has_head || l < s {
                0
            } else {
                1
            }
        }
    };

    // Try with every stage carrying >= 1 layer first; fall back to allowing 0-layer
    // embed/head-only stages if strict non-empty packing is infeasible.
    for strict_non_empty in [true, false] {
        // Minimize the max metric first, then minimize squared deviation from
        // the cluster-wide mean subject to that cap. Use identical transitions
        // in both passes so reconstruction can never cross an invalid boundary.
        let mut parent = vec![vec![None; l + 1]; last + 1];
        let mut pass = |cap: f64, target: f64| {
            let mut cost = vec![vec![f64::INFINITY; l + 1]; last + 1];
            // Pass 1 takes the max over stages and the headroom metric is negative.
            cost[0][0] = if cap.is_infinite() { f64::MIN } else { 0.0 };
            for &Choice { stage, from, to, node } in &choices {
                let budget = budgets[node];
                let (_, _, fixed) = stage_fixed_gb(stage);
                let min_k = min_layers_per_stage(strict_non_empty, stage);
                for prev_l in 0..=l {
                    let prev = cost[from][prev_l];
                    if !prev.is_finite() {
                        continue;
                    }
                    for next_l in prev_l + min_k..=end_limits[node][prev_l] {
                        if model.decoder_start_layer == Some(next_l as u32) {
                            continue;
                        }
                        let w = fixed + (prefix[next_l] - prefix[prev_l]);
                        if w > budget + 1e-9 || (budget == 0.0 && w > 1e-12) {
                            break;
                        }
                        let u = objective.metric(w, budget);
                        if u > cap {
                            break;
                        }
                        if cap.is_infinite() {
                            cost[to][next_l] = cost[to][next_l].min(prev.max(u));
                        } else {
                            let dev = u - target;
                            let cand = prev + dev * dev;
                            if cand + 1e-12 < cost[to][next_l] {
                                cost[to][next_l] = cand;
                                parent[to][next_l] = Some((from, node, prev_l));
                            }
                        }
                    }
                }
            }
            cost[last][l]
        };
        let t_star = pass(f64::INFINITY, 0.0);
        if !t_star.is_finite() {
            continue;
        }
        let total_budget: f64 = budgets.iter().sum();
        let target = match objective {
            Objective::Utilization if total_budget > 0.0 => {
                (model.total_weight_gb() / total_budget).min(t_star)
            }
            Objective::Utilization => 0.0,
            Objective::Headroom => ((model.total_weight_gb() - total_budget) / s as f64).min(t_star),
        };
        if !pass(t_star + 1e-9, target).is_finite() {
            continue;
        }

        // Reconstruct stage order and contiguous layer boundaries together.
        let mut assignments = Vec::with_capacity(s);
        let mut actual_max = f64::NEG_INFINITY;
        let (mut state, mut end_layer) = (last, l);
        for stage in (0..s).rev() {
            let (from, owner, start_layer) = parent[state][end_layer]?;
            let (has_embed, has_head, fixed) = stage_fixed_gb(stage);
            let weight_gb = fixed + (prefix[end_layer] - prefix[start_layer]);
            let budget = budgets[owner];
            let utilization = if budget > 0.0 {
                weight_gb / budget
            } else {
                0.0
            };
            actual_max = actual_max.max(objective.metric(weight_gb, budget));
            let node = nodes[owner];
            assignments.push(StageAssignment {
                node_id: node.id.clone(),
                addr: node.addr,
                range: PipelineStageRange {
                    stage_idx: stage as u16,
                    total_stages: s as u16,
                    start_layer: start_layer as u32,
                    end_layer: end_layer as u32,
                    has_embed,
                    has_head,
                },
                weight_gb,
                usable_budget_gb: budget,
                total_vram_gb: node.total_vram_gb,
                free_vram_gb: (node.total_vram_gb - weight_gb).max(0.0),
                budget_utilization: utilization,
            });
            state = from;
            end_layer = start_layer;
        }
        assignments.reverse();
        return Some((actual_max, assignments));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn make_node(id: &str, octet: u8, total_vram_gb: f64, kv_gb: f64, ws_gb: f64) -> ClusterNodeSpec {
        ClusterNodeSpec::new(
            id,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, octet)), 9100 + octet as u16),
            total_vram_gb,
            kv_gb,
            ws_gb,
        )
    }

    fn verify_contiguous_plan(
        plan: &[StageAssignment],
        expected_stages: usize,
        expected_layers: u32,
    ) {
        assert_eq!(plan.len(), expected_stages);
        let mut cursor = 0u32;
        let mut total_layers = 0u32;
        let mut embed_count = 0usize;
        let mut head_count = 0usize;

        for (idx, stage) in plan.iter().enumerate() {
            assert_eq!(stage.range.stage_idx as usize, idx);
            assert_eq!(stage.range.total_stages as usize, expected_stages);
            assert_eq!(
                stage.range.start_layer, cursor,
                "gap or overlap at stage {}",
                idx
            );
            assert!(stage.range.end_layer >= stage.range.start_layer);
            assert!(
                stage.weight_gb <= stage.usable_budget_gb + 1e-9,
                "stage {} exceeded budget: {:.2} > {:.2}",
                idx,
                stage.weight_gb,
                stage.usable_budget_gb
            );
            if stage.range.has_embed {
                embed_count += 1;
            }
            if stage.range.has_head {
                head_count += 1;
            }
            total_layers += stage.range.layer_count();
            cursor = stage.range.end_layer;
        }
        assert_eq!(cursor, expected_layers);
        assert_eq!(total_layers, expected_layers);
        assert_eq!(embed_count, 1);
        assert_eq!(head_count, 1);
        assert!(plan[0].range.has_embed);
    }

    #[test]
    fn planner_engram_reorders_for_two_tables_and_keeps_ced_bridge_local() {
        // The largest node cannot take the entire encoder prefix. Only one
        // smaller node has enough page cache for the other table.
        let nodes: Vec<_> = [
            ("node-a", 91.0, 72.0),
            ("node-b", 39.0, 28.0),
            ("node-c", 25.0, 68.0),
            ("node-d", 25.0, 18.0),
            ("node-e", 25.0, 16.0),
            ("node-f", 25.0, 20.0),
            ("node-g", 20.0, 12.0),
        ].into_iter().enumerate().map(|(i, (name, vram, ram))| {
            let mut node = make_node(name, i as u8 + 1, vram, 1.0, 2.0);
            node.host_ram_gb = Some(ram);
            node
        }).collect();
        for (model, expected_gb, table_bytes) in [
            (ModelLayerCostSpec::deepseek_v41_ud_iq2_m(), 195.2, 67_600_000_000),
            (ModelLayerCostSpec::deepseek_v41_iq3_xxs(), 215.6, 80_600_000_000),
        ] {
            assert!((model.total_weight_gb() - expected_gb).abs() < 1e-8);
            assert_eq!(model.layer_host_ram_bytes(1), table_bytes);
            assert_eq!(model.layer_host_ram_bytes(14), table_bytes);
            assert_eq!(model.layer_host_ram_bytes(19), 0);
            let fixed = PlannerOptions::default().allow_host_table_reordering(false);
            assert!(plan_asymmetric_pp_with_options(&nodes, &model, fixed).is_err());
            let plan = plan_asymmetric_pp(&nodes, &model).unwrap();
            verify_contiguous_plan(&plan, 7, 40);
            let owner = |layer| plan.iter().find(|s| s.range.contains_layer(layer)).unwrap();
            assert_ne!(owner(1).node_id, owner(14).node_id);
            assert!(owner(19).range.contains_layer(20));
            for node in &nodes {
                let stage = plan.iter().find(|s| s.node_id == node.id).unwrap();
                assert!(stage.range.layer_count() > 0);
                assert!(stage.weight_gb + node.kv_reserve_gb + node.workspace_gb
                    <= node.total_vram_gb + 1e-9);
                let owns_table = stage.range.contains_layer(1) || stage.range.contains_layer(14);
                assert_eq!(owns_table, node.host_ram_gb.unwrap() >= 68.0);
            }
        }
    }

    #[test]
    fn planner_engram_enforces_ram_floor_oversubscription_and_distinct_hosts() {
        let mut nodes = [make_node("node-a", 1, 10.0, 1.0, 1.0)];
        let mut model = ModelLayerCostSpec::uniform(3, 0.1, 0.1, 1.0);
        let table = LayerHostTableSpec { layer: 0, table_gb: 9.0, min_host_ram_gb: 7.0 };
        model.host_tables.push(table);
        assert!(plan_asymmetric_pp(&nodes, &model).is_err());
        nodes[0].host_ram_gb = Some(6.5);
        assert!(plan_asymmetric_pp(&nodes, &model).is_err());
        nodes[0].host_ram_gb = Some(7.0);
        verify_contiguous_plan(&plan_asymmetric_pp(&nodes, &model).unwrap(), 1, 3);
        let mut options = PlannerOptions::default().allow_host_table_reordering(true);
        options.max_host_oversub_ratio = 1.0;
        assert!(plan_asymmetric_pp_with_options(&nodes, &model, options).is_err());
        nodes[0].host_ram_gb = Some(40.0);
        model.host_tables.push(LayerHostTableSpec { layer: 2, ..table });
        assert!(plan_asymmetric_pp(&nodes, &model).is_err());
        model.host_tables[1].layer = 3;
        assert!(matches!(plan_asymmetric_pp(&nodes, &model),
            Err(PipelineError::InvalidModelSpec(_))));
    }

    #[test]
    fn planner_248gb_seven_node_heterogeneous_minimax_iq4_xs() {
        // Heterogeneous 7-node 248 GB cluster (1x96 + 1x32 + 5x24 GB), supplied unsorted to also
        // verify automatic placement of the largest-VRAM node at stage 0.
        let nodes = vec![
            make_node("gpu-c", 3, 24.0, 2.0, 1.5),
            make_node("gpu-a", 1, 96.0, 8.0, 4.0),
            make_node("gpu-d", 4, 24.0, 2.0, 1.5),
            make_node("gpu-b", 2, 32.0, 2.5, 1.5),
            make_node("gpu-e", 5, 24.0, 2.0, 1.5),
            make_node("gpu-f", 6, 24.0, 2.0, 1.5),
            make_node("gpu-g", 7, 24.0, 2.0, 1.5),
        ];
        let model = ModelLayerCostSpec::minimax_m3_iq4_xs();
        let plan = plan_asymmetric_pp(&nodes, &model).unwrap();

        verify_contiguous_plan(&plan, 7, 60);
        // Largest card owns stage 0 (embed) and carries the heaviest layer share.
        assert_eq!(plan[0].node_id, "gpu-a");
        assert_eq!(plan[1].node_id, "gpu-b");
        assert!(plan[0].range.layer_count() >= 22);
        assert!(plan[0].range.layer_count() > plan[1].range.layer_count());
        assert!(plan[1].range.layer_count() > plan[2].range.layer_count());
        assert!(plan[6].range.has_head);

        // With proportional reserves (zero fixed reserve override) verify exact 24/8/6/6/6/6/4+head!
        let proportional_nodes = vec![
            make_node("gpu-a", 1, 96.0, 0.0, 0.0),
            make_node("gpu-b", 2, 32.0, 0.0, 0.0),
            make_node("gpu-c", 3, 24.0, 0.0, 0.0),
            make_node("gpu-d", 4, 24.0, 0.0, 0.0),
            make_node("gpu-e", 5, 24.0, 0.0, 0.0),
            make_node("gpu-f", 6, 24.0, 0.0, 0.0),
            make_node("gpu-g", 7, 24.0, 0.0, 0.0),
        ];
        let exact_plan = plan_asymmetric_pp(&proportional_nodes, &model).unwrap();
        verify_contiguous_plan(&exact_plan, 7, 60);
        let counts: Vec<u32> = exact_plan.iter().map(|s| s.range.layer_count()).collect();
        assert_eq!(counts, vec![24, 8, 6, 6, 6, 6, 4]);
        assert!(exact_plan[0].range.has_embed && !exact_plan[0].range.has_head);
        assert!(!exact_plan[6].range.has_embed && exact_plan[6].range.has_head);
    }

    #[test]
    fn planner_200gb_seven_node_fallback_minimax_iq3_s() {
        // Heterogeneous 7-node 200 GB cluster (1x48 + 1x32 + 5x24 GB) with IQ3_S preset.
        let nodes = vec![
            make_node("gpu-a", 1, 48.0, 3.5, 2.0),
            make_node("gpu-b", 2, 32.0, 2.5, 1.5),
            make_node("gpu-c", 3, 24.0, 2.0, 1.5),
            make_node("gpu-d", 4, 24.0, 2.0, 1.5),
            make_node("gpu-e", 5, 24.0, 2.0, 1.5),
            make_node("gpu-f", 6, 24.0, 2.0, 1.5),
            make_node("gpu-g", 7, 24.0, 2.0, 1.5),
        ];
        let model = ModelLayerCostSpec::minimax_m3_iq3_s();
        let plan = plan_asymmetric_pp(&nodes, &model).unwrap();

        verify_contiguous_plan(&plan, 7, 60);
        assert!(plan[0].range.layer_count() >= 14);
        assert!(plan[1].range.layer_count() >= 9);
        assert!(plan.iter().all(|s| s.free_vram_gb >= 3.5));
    }

    #[test]
    fn planner_colocates_embed_and_head_when_tail_node_is_small() {
        let nodes = vec![
            make_node("gpu-large", 1, 96.0, 4.0, 2.0),
            make_node("gpu-small", 2, 12.0, 2.0, 2.0), // 8 GB usable budget
        ];
        let model = ModelLayerCostSpec::uniform(20, 3.0, 7.5, 3.0);
        // Tail node has 8 GB usable budget, so SplitEnds (head=7.5 GB + 1 layer=3.0 GB = 10.5 GB)
        // cannot hold layers + head cleanly, while CoLocatedOnStage0 puts embed+head on stage 0.
        let plan = plan_asymmetric_pp(&nodes, &model).unwrap();
        verify_contiguous_plan(&plan, 2, 20);
        assert!(plan[0].range.has_embed);
        assert!(plan[0].range.has_head);
        assert!(!plan[1].range.has_head);
        assert!(plan[1].range.layer_count() >= 2);
    }

    #[test]
    fn planner_rejects_undersized_cluster_with_insufficient_vram() {
        let nodes = vec![
            make_node("gpu-a", 1, 24.0, 2.0, 2.0),
            make_node("gpu-b", 2, 24.0, 2.0, 2.0),
            make_node("gpu-c", 3, 24.0, 2.0, 2.0),
        ];
        let model = ModelLayerCostSpec::minimax_m3_iq4_xs();
        let err = plan_asymmetric_pp(&nodes, &model).unwrap_err();
        match err {
            PipelineError::InsufficientVram {
                required_gb,
                available_gb,
                ..
            } => {
                assert!(required_gb > 190.0);
                assert!((available_gb - 60.0).abs() < 1e-6);
            }
            other => panic!("expected InsufficientVram, got {:?}", other),
        }
    }

    #[test]
    fn planner_rejects_discrete_layer_packing_infeasibility() {
        // Total budget = 9.0 GB >= total weight 8.0 GB, but each card has 4.5 GB and
        // each layer is 5.0 GB (impossible to split a single layer across cards).
        let nodes = vec![
            make_node("gpu-a", 1, 6.0, 1.0, 0.5),
            make_node("gpu-b", 2, 6.0, 1.0, 0.5),
        ];
        let model = ModelLayerCostSpec::uniform(1, 1.5, 1.5, 5.0);
        assert!(matches!(
            plan_asymmetric_pp(&nodes, &model),
            Err(PipelineError::InsufficientVram { .. })
        ));
    }

    /// Nodes `node-a`, `node-b`, ... reserving 0.5 GB KV and 0.5 GB workspace each.
    fn cluster(vram_gb: &[f64]) -> Vec<ClusterNodeSpec> {
        vram_gb.iter().enumerate().map(|(i, &gb)| {
            make_node(&format!("node-{}", (b'a' + i as u8) as char), i as u8 + 1, gb, 0.5, 0.5)
        }).collect()
    }

    fn min_free_gb(plan: &[StageAssignment]) -> f64 {
        plan.iter().map(|s| s.free_vram_gb).fold(f64::INFINITY, f64::min)
    }

    #[test]
    fn planner_nemochonk_presets_follow_the_block_schedule() {
        for (model, blocks, file_gb, kinds_mib) in [
            (ModelLayerCostSpec::nemochonk_nano_mxfp4(), 40, 49.7165, [139.2, 62.7, 1697.5, 1731.0]),
            (ModelLayerCostSpec::nemochonk_flash_q2k(), 52, 178.9285, [448.4, 191.3, 4833.5, 4921.7]),
            (ModelLayerCostSpec::nemochonk_flash_mxfp4(), 52, 217.3192, [448.4, 191.3, 5925.5, 6013.7]),
        ] {
            // Tensor bytes sit just under the GGUF file, which adds metadata.
            let total = model.total_weight_gb();
            assert!(total < file_gb && total > file_gb - 0.05, "{total} GB vs {file_gb} GB file");
            assert_eq!(model.total_layers, blocks);
            // Dense FFN, GDP only, sparse attention + MoE, GDP + MoE.
            for (layer, mib) in [0, 2, 3, 4].into_iter().zip(kinds_mib) {
                assert!((model.per_layer_gb[layer] * 1024.0 - mib).abs() < 0.05, "block {layer}");
            }
            assert_eq!(model.per_layer_gb[blocks as usize - 1], model.per_layer_gb[0]);
            assert!(model.head_gb > model.embed_gb);
        }
    }

    #[test]
    fn planner_max_min_free_keeps_nine_gb_free_for_flash_q2k_on_seven_cards() {
        // One 96 GB, one 32 GB and five 24 GB cards, listed unsorted.
        let nodes = cluster(&[24.0, 96.0, 24.0, 32.0, 24.0, 24.0, 24.0]);
        let model = ModelLayerCostSpec::nemochonk_flash_q2k();
        let plan = plan_max_min_free(&nodes, &model, HeadPlacementPolicy::SplitEnds).unwrap();
        verify_contiguous_plan(&plan, 7, 52);
        assert!(plan[6].range.has_head);
        let mut owners: Vec<_> = plan.iter().map(|s| s.node_id.as_str()).collect();
        owners.sort_unstable();
        owners.dedup();
        assert_eq!(owners.len(), 7);
        assert!(min_free_gb(&plan) >= 9.0, "min free {:.2} GB", min_free_gb(&plan));
        // Largest-first order cannot keep 9 GB free on every card.
        let options = PlannerOptions {
            head_policy: HeadPlacementPolicy::SplitEnds,
            sort_largest_first: true,
        };
        let fixed = plan_asymmetric_pp_with_options(&nodes, &model, options).unwrap();
        assert!(min_free_gb(&fixed) < 9.0);
    }

    #[test]
    fn planner_max_min_free_places_the_largest_card_inside_for_flash_mxfp4() {
        let nodes = cluster(&[96.0, 32.0, 24.0, 24.0, 24.0, 24.0, 24.0]);
        let model = ModelLayerCostSpec::nemochonk_flash_mxfp4();
        // With the largest card at stage 0 the 24 GB tail cards run out of memory.
        assert!(matches!(
            plan_asymmetric_pp(&nodes, &model),
            Err(PipelineError::InsufficientVram { .. })
        ));
        let plan = plan_max_min_free(&nodes, &model, HeadPlacementPolicy::Auto).unwrap();
        verify_contiguous_plan(&plan, 7, 52);
        assert!(plan[6].range.has_head);
        let large = plan.iter().position(|s| s.node_id == "node-a").unwrap();
        assert!(large > 0 && large < 6, "largest card at stage {large}");
        assert!(min_free_gb(&plan) > 1.5, "min free {:.2} GB", min_free_gb(&plan));
    }

    #[test]
    fn planner_max_min_free_fits_nemochonk_nano_on_two_or_three_cards() {
        let model = ModelLayerCostSpec::nemochonk_nano_mxfp4();
        let split = HeadPlacementPolicy::SplitEnds;
        let plan = plan_max_min_free(&cluster(&[24.0, 32.0]), &model, split).unwrap();
        verify_contiguous_plan(&plan, 2, 40);
        assert!(min_free_gb(&plan) > 2.5, "min free {:.2} GB", min_free_gb(&plan));
        let plan = plan_max_min_free(&cluster(&[24.0; 3]), &model, split).unwrap();
        verify_contiguous_plan(&plan, 3, 40);
        assert!(min_free_gb(&plan) > 7.0, "min free {:.2} GB", min_free_gb(&plan));
        assert!(matches!(
            plan_max_min_free(&cluster(&[24.0; 2]), &model, HeadPlacementPolicy::Auto),
            Err(PipelineError::InsufficientVram { .. })
        ));
    }
}
