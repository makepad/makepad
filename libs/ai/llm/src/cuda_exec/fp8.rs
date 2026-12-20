//! Lower logical E4M3 attention views to scaled, token-major CUDA storage.
//! Only state tensors carry headers. FP8 weights retain their GGUF layout.
use super::*;
use crate::runtime::{AttentionQueryLayout, HybridLayerSpec};
use crate::session::cache_head_width;
use crate::TensorLayout;

/// Retain the complete allocation as the graph's root. SetRows sees the
/// projection width and the physical row pitch through a logical view.
pub(super) fn import_cache(
    ctx: &mut Context,
    spec: &HybridDecodeSpec,
    cache: Option<&mut HybridSharedCacheTensorIds>,
) -> Result<()> {
    let Some(cache) = cache else { return Ok(()) };
    for layer in &spec.layers {
        let HybridLayerSpec::Attention { layer_index, decode, .. } = layer else { continue };
        if decode.cache.k_type != TensorType::F8E4M3 {
            continue;
        }
        let ids = cache.attention.get_mut(layer_index)
            .ok_or_else(|| LlamaError::format("missing FP8 attention layer"))?;
        let heads = i64::from(decode.block.kv_head_count);
        for (id, d) in [(&mut ids.k_cache, decode.block.k_head_dim), (&mut ids.v_cache, decode.block.v_head_dim)] {
            let root = ctx.tensor(*id).ok_or_else(|| LlamaError::format("missing FP8 cache"))?;
            let stride = i64::from(cache_head_width(d, TensorType::F8E4M3)?);
            if root.desc.ty != TensorType::F8E4M3 || heads == 0 || root.ne[0] != heads * stride
                || root.ne[1] != i64::from(decode.cache.max_context) || root.ne[2] != 1
            {
                return Err(LlamaError::format("FP8 cache does not include one scale per head"));
            }
            *id = ctx.view_3d(*id, heads * i64::from(d), root.ne[1], 1, root.nb[1], root.nb[2], 0)
                .map_err(LlamaError::format)?;
        }
    }
    Ok(())
}

// The generic builder expresses some prefill shapes as
// contiguous(permute(V^T * softmax(K * Q, mask))). Fuse the whole chain
// before planning so no score matrix or unscaled FP8 transpose is allocated.
fn expanded_attention(tensors: &[Tensor], flat: TensorId) -> Option<([TensorId; 4], f32)> {
    let op = |id: TensorId, kind| (tensors[id].op == kind).then_some(&tensors[id]);
    let perm = op(op(flat, Op::Cont)?.src[0]?, Op::Permute)?;
    let pv = op(perm.src[0]?, Op::MulMat)?;
    let softmax = op(pv.src[1]?, Op::SoftMax)?;
    let qk = op(softmax.src[0]?, Op::MulMat)?;
    let k = qk.src[0]?;
    let v = op(op(pv.src[0]?, Op::Cont)?.src[0]?, Op::Transpose)?.src[0]?;
    if tensors[k].desc.ty != TensorType::F8E4M3 || tensors[v].desc.ty != TensorType::F8E4M3 {
        return None;
    }
    Some(([qk.src[1]?, k, v, softmax.src[1]?], softmax.op_param_f32(0)))
}

pub(super) fn prepare(
    ctx: &mut Context,
    spec: &HybridDecodeSpec,
    decode: &mut HybridDecodeGraph,
) -> Result<Option<TensorId>> {
    let mut views = HashMap::new();
    let layers = spec.layers.iter().filter_map(|l| match l {
        HybridLayerSpec::Attention { decode, .. } => Some(decode),
        _ => None,
    });
    for (view, layer) in decode.attention_cache_views.iter().zip(layers) {
        if layer.cache.k_type != TensorType::F8E4M3 {
            continue;
        }
        for (id, d) in [(view.k_cache_view, layer.block.k_head_dim), (view.v_cache_view, layer.block.v_head_dim)] {
            let head = cache_head_width(d, TensorType::F8E4M3)? as usize;
            let row = head * view.kv_head_count as usize;
            let t = &ctx.tensors()[id];
            let (root, _) = resolve_root(ctx.tensors(), id)?;
            let cache = &ctx.tensors()[root];
            if cache.nb[1] != row || view.graph_key_base.checked_add(view.graph_key_count)
                .is_none_or(|end| end > cache.ne[1] as usize)
            {
                return Err(LlamaError::format("invalid scaled FP8 KV window"));
            }
            let layout = TensorLayout::from_parts(4, &t.ne, &[1, head, row, cache.nb[2]])
                .map_err(LlamaError::format)?;
            ctx.set_tensor_layout(id, layout).map_err(LlamaError::format)?;
            ctx.tensor_mut(id).unwrap().view_offs = view.graph_key_base * row;
            views.insert(id, layer);
        }
    }
    if views.is_empty() {
        return Ok(None);
    }

    let mut sparse_queries = None;
    let mut fused = false;
    let mut consumed = HashSet::new();
    for &id in &decode.graph.nodes {
        let t = &ctx.tensors()[id];
        consumed.extend(t.src.iter().flatten().copied());
        consumed.extend(t.view_src);
        if t.op == Op::Permute && t.view_src.is_some_and(|src| views.contains_key(&src)) {
            let [unit, head, row, batch] = ctx.tensors()[t.view_src.unwrap()].nb;
            let layout = TensorLayout::from_parts(4, &t.ne, &[unit, row, head, batch])
                .map_err(LlamaError::format)?;
            ctx.set_tensor_layout(id, layout).map_err(LlamaError::format)?;
        } else if let Some((src, scale)) = expanded_attention(ctx.tensors(), id) {
            let flat = ctx.tensor_mut(id).unwrap();
            flat.op = Op::FlashAttnExt;
            flat.src.fill(None);
            for (slot, input) in flat.src.iter_mut().zip(src) {
                *slot = Some(input);
            }
            flat.set_op_param_f32(0, scale);
            fused = true;
        }
        let t = &ctx.tensors()[id];
        if t.op != Op::FlashAttnExt { continue }
        let Some(k) = t.src[1].map(|k| &ctx.tensors()[k]) else { continue };
        let Some(layer) = k.view_src.and_then(|id| views.get(&id)) else { continue };
        let kc = k.ne[1];
        let n_q = ctx.tensors()[t.src[0].unwrap()].ne[1];
        let flash = ctx.tensor_mut(id).unwrap();
        flash.set_op_param_i32(4, 0);
        if layer.block.causal_window.is_none() {
            if let AttentionQueryLayout::BlockSparse { sparse, .. } = &layer.block.q_layout {
                if kc > i64::from(sparse.dense_threshold) {
                    sparse_queries = Some(n_q);
                    flash.set_op_param_i32(4, sparse.block_size as i32);
                    flash.set_op_param_i32(5, sparse.top_blocks as i32);
                    flash.set_op_param_i32(6, sparse.sink_blocks as i32);
                    flash.set_op_param_i32(7, sparse.local_window as i32);
                }
            }
        }
    }
    if fused {
        // Preserve the original output order, including state and carry writes.
        let old = std::mem::take(&mut decode.graph);
        for id in old.nodes {
            if !consumed.contains(&id) {
                decode.graph.build_forward_expand(ctx, id).map_err(LlamaError::format)?;
            }
        }
    }
    // QSA takes bounds relative to this graph's window. Its absolute
    // scatter indices must remain unchanged, including on graph replay.
    let Some(n) = sparse_queries else { return Ok(None) };
    let bounds = ctx.new_named_tensor("qsa.bounds", TensorType::I32, 2, &[n, 2], crate::BufferUsage::Activations)
        .map_err(LlamaError::format)?;
    ctx.tensor_mut(bounds).unwrap().set_input();
    decode.graph.leafs.push(bounds);
    Ok(Some(bounds))
}
