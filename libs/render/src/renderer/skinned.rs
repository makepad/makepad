//! Skin rigs, SDF shadow atlases and the GPU-skinned character lane.

use super::*;

/// A morphing character's 32 target weights in the joint palette texture.
const MORPH_WEIGHT_TEXELS: usize = 8;

impl Renderer {
    /// Is this rig's rest mesh resident? See [`Self::upload_skin_rig`].
    pub fn skin_rig_loaded(&self, rig: u64) -> bool {
        self.skin_rig_geometries.iter().any(|(k, _, _)| *k == rig)
    }

    /// The animation belongs to the rig's nodes, shared by its geometry LODs.
    pub fn skin_morph_pose(&self, rig: u64) -> Option<crate::asset_morph::MorphPose<'_>> {
        Some(crate::asset_morph::MorphPose::new(self.skin_morph_source(rig)?))
    }

    /// The morph source a rig's pose is sampled from: its own, or its first
    /// LOD's. The LODs share the rig's nodes and so its weights.
    fn skin_morph_source(&self, rig: u64) -> Option<&crate::asset_morph::AssetMorph> {
        let morph = self.skin_morphs.get(&rig).or_else(||
            self.skin_lods.get(&rig)?.iter().find_map(|(_, lod)| lod.morph.as_ref()))?;
        Some(&morph.source)
    }

    /// Upload a rig's GPU rest bundle once (`SkinnedModel::rest_gpu`): the
    /// chart-split rest mesh plus its rest-pose AO atlas as an R8 texture.
    /// Every character wearing the rig shares both; the per-frame upload for
    /// a character is its joint palette. Idempotent per rig key.
    pub fn upload_skin_rig(&mut self, cx: &mut Cx, rig: u64, rest: crate::skin::SkinRestGpu) {
        if self.skin_rig_loaded(rig) {
            return;
        }
        self.install_uploaded_skin_rig(rig, UploadedSkinRig::upload(cx, rest));
    }

    pub fn install_uploaded_skin_rig(&mut self, rig: u64, uploaded: UploadedSkinRig) {
        if !self.skin_rig_loaded(rig) {
            self.model_asset_revision = self.model_asset_revision.wrapping_add(1);
            self.skin_lods.insert(rig,uploaded.lods);
            if let Some(morph)=uploaded.morph{self.skin_morphs.insert(rig,morph);}
            if let Some(sdf)=uploaded.sdf{self.skin_prepared_sdf.insert(rig,sdf);}
            self.skin_material_draws.insert(rig,uploaded.materials);
            self.skin_rig_geometries.push((rig, uploaded.geometry, uploaded.ao_map));
        }
    }

    /// Retire the rig between batches, after the caller has stopped issuing
    /// draws for its old key. Forks keep their own handles. Recorded draw lists
    /// pin their geometries and textures through normal platform retirement.
    pub fn unload_skin_rig(&mut self, rig: u64) -> bool {
        let Some(at) = self.skin_rig_geometries.iter().position(|(key, _, _)| *key == rig) else { return false };
        self.skin_rig_geometries.swap_remove(at);
        self.skin_lods.remove(&rig);
        self.skin_morphs.remove(&rig);
        self.skin_material_draws.remove(&rig);
        self.skin_prepared_sdf.remove(&rig);
        self.sdf_atlas_tex.retain(|(key, _)| *key != rig);
        self.model_asset_revision = self.model_asset_revision.wrapping_add(1);
        true
    }

    /// Upload one delivered SDF atlas as an R8 texture + its addressing
    /// meta. The runtime cost of a caster's whole shadow tier is this
    /// texture plus one instanced quad per caster per frame.
    pub(super) fn upload_sdf_atlas(
        cx: &mut Cx,
        atlas: crate::shadow_sdf::ShadowSdfAtlas,
    ) -> (Texture, SdfMeta) {
        let (w, h) = (atlas.width(), atlas.height());
        let meta = SdfMeta {
            rect: vec4(atlas.rect.0, atlas.rect.1, atlas.rect.2, atlas.rect.3),
            rows: atlas.rows,
            band_world: atlas.band_world,
            len_per_unit: atlas.len_per_unit,
        };
        let tex = Texture::new_with_format(
            cx,
            TextureFormat::VecRu8 {
                width: w,
                height: h,
                data: Some(atlas.pixels),
                unpack_row_length: None,
                updated: TextureUpdated::Full,
            },
        );
        (tex, meta)
    }

    /// The offline `.shadowsdf` sidecar for `glb` (tools/ao_bake), if it can
    /// be trusted. Three gates, all falling back to the off-thread bake
    /// rather than erroring:
    ///  - FRESH: sidecar mtime newer than the glb's (the `.aomesh` rule) —
    ///    a re-exported model must not keep its old silhouette.
    ///  - KEYED: `expect_hash` (a rig's rest hash, the `.skinao` scheme)
    ///    must match when the caller has one.
    ///  - THIS SUN: the bake projects at the sun's elevation
    ///    (`len_per_unit`), so a sidecar baked for a different sun would
    ///    draw every shadow at the wrong length. The tolerance only absorbs
    ///    normalisation ulps, not a different sky.
    /// A baked silhouette serves ANY sun whose shadow length is within a
    /// sane stretch of the baked one — the instance build stretches the
    /// sample window along the sun axis by the ratio (play-session-1 entry
    /// 18: exact-length matching rejected every sidecar the moment a level
    /// authored its own `time_of_day`, and the whole dynamic tier fell to
    /// blobs). Past the band the stretch distorts (a noon bake pulled to a
    /// sunset length smears) — those keep the blob tier.
    pub(super) fn sun_len_compatible(baked: f32, now: f32) -> bool {
        baked > 0.0 && now > 0.0 && (0.2..=5.0).contains(&(now / baked))
    }

    pub(super) fn load_shadow_sdf_sidecar(
        sidecar: &std::path::Path,
        glb: &std::path::Path,
        expect_hash: Option<u64>,
        sun: &SunLight,
    ) -> Option<crate::shadow_sdf::ShadowSdfAtlas> {
        // Staleness by mtime is only meaningful for checkout files with no
        // recorded identity. A caller that KNOWS the expected content hash
        // (store-streamed rigs — the cache writes both files at arbitrary
        // times) must not lose its shadows to write ordering.
        if expect_hash.is_none() {
            let stamp =
                |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            if stamp(sidecar)? <= stamp(glb)? {
                return None;
            }
        }
        let (atlas, hash) =
            crate::shadow_sdf::ShadowSdfAtlas::from_shadowsdf(&std::fs::read(sidecar).ok()?)?;
        if expect_hash.is_some_and(|h| h != hash) {
            return None;
        }
        if !Self::sun_len_compatible(atlas.len_per_unit, sun.shadow_len_per_unit()) {
            return None;
        }
        Some(atlas)
    }

    /// Resolve each rig's SDF atlas from its offline `.shadowsdf` sidecar
    /// (tools/ao_bake), once per rig per sun era. There is NO runtime
    /// silhouette baking — the sidecar IS the tier: a fresh, hash-matched,
    /// same-sun file uploads; anything else caches a `None` and the rig's
    /// characters keep the blob tier (re-tried only when the sun changes —
    /// [`Self::sdf_baked_sun_len`]).
    pub(super) fn seed_skinned_sdf(&mut self, cx: &mut Cx, items: &[SkinnedDraw], sun: &SunLight) {
        for item in items {
            if self.sdf_atlas_tex.iter().any(|(r, _)| *r == item.rig) {
                continue;
            }
            if let Some(prepared)=self.skin_prepared_sdf.get(&item.rig){
                let payload=prepared.as_ref().filter(|(_,meta)|Self::sun_len_compatible(meta.len_per_unit,sun.shadow_len_per_unit())).cloned();
                self.sdf_atlas_tex.push((item.rig,payload));continue;
            }
            let payload = item.sdf_sidecar.as_ref().and_then(|(glb, hash)| {
                let sidecar = std::path::PathBuf::from(format!("{glb}.shadowsdf"));
                Self::load_shadow_sdf_sidecar(
                    &sidecar,
                    std::path::Path::new(glb),
                    Some(*hash),
                    sun,
                )
            });
            let payload = match payload {
                Some(atlas) => {
                    log!(
                        "shadow sdf: rig {} atlas from sidecar ({}x{} R8, {} rows, {} bytes)",
                        item.rig,
                        atlas.width(),
                        atlas.height(),
                        atlas.rows,
                        atlas.pixels.len()
                    );
                    Some(Self::upload_sdf_atlas(cx, atlas))
                }
                None => {
                    log!(
                        "shadow sdf: rig {} has no loadable sidecar for this sun — blob tier \
                         (bake one with tools/ao_bake)",
                        item.rig
                    );
                    None
                }
            };
            self.sdf_atlas_tex.push((item.rig, payload));
        }
    }

    /// Resolve a dynamic MODEL's yaw-only SDF atlas from its offline
    /// `.shadowsdf` sidecar, once per model per sun era — the rig rule
    /// above, keyed by asset id ([`Self::models_root`]) instead of rest
    /// hash. No sidecar = its instances keep the blob tier.
    pub(super) fn seed_model_sdf(&mut self, cx: &mut Cx, key: &str, sun: &SunLight) {
        if self.model_sdf_tex.contains_key(key) {
            return;
        }
        if let Some((_,model))=self.static_models.iter().find(|(id,_)|id==key){
            if let Some(prepared)=&model.prepared_sdf{
                let payload=prepared.as_ref().filter(|(_,meta)|Self::sun_len_compatible(meta.len_per_unit,sun.shadow_len_per_unit())).cloned();
                self.model_sdf_tex.insert(key.to_string(),payload);return;
            }
        }
        // Bytes that arrived with the model (asset store) outrank the
        // checkout sidecar; they carry no mtime, only the sun gate applies.
        let streamed = self.model_sdf_bytes.get(key).and_then(|bytes| {
            let (atlas, _hash) = crate::shadow_sdf::ShadowSdfAtlas::from_shadowsdf(bytes)?;
            Self::sun_len_compatible(atlas.len_per_unit, sun.shadow_len_per_unit())
                .then_some(atlas)
        });
        #[cfg(not(target_arch = "wasm32"))]
        let from_disk = || {
            let glb = Self::models_root().join(format!("{key}.glb"));
            let sidecar = Self::models_root().join(format!("{key}.shadowsdf"));
            Self::load_shadow_sdf_sidecar(&sidecar, &glb, None, sun)
        };
        #[cfg(target_arch = "wasm32")]
        let from_disk = || None;
        let payload = match streamed.or_else(from_disk) {
            Some(atlas) => {
                log!(
                    "shadow sdf: model {} atlas from sidecar ({}x{} R8, {} rows, {} bytes)",
                    key,
                    atlas.width(),
                    atlas.height(),
                    atlas.rows,
                    atlas.pixels.len()
                );
                Some(Self::upload_sdf_atlas(cx, atlas))
            }
            None => {
                log!(
                    "shadow sdf: model {key} has no loadable sidecar for this sun — blob tier \
                     (bake one with tools/ao_bake)"
                );
                None
            }
        };
        self.model_sdf_tex.insert(key.to_string(), payload);
    }

    /// Pack EVERY character's joint palette into the shared RGBA32F texture,
    /// once per frame, BEFORE the GPU lightmap encodes its passes: the
    /// bake's skinned depth passes and the visible skinned draw bind this
    /// same texture, so a character shadows in exactly the pose it draws
    /// in. Fills [`Self::skin_joint_bases`] (-1 = no palette). A character
    /// whose rig morphs also gets its 32 morph weights, eight texels after
    /// its joints ([`Self::skin_morph_bases`]): on the instance stream they
    /// took the record past WebGL2's attribute limits.
    ///
    /// Deliberately un-culled: an off-screen character still casts into a
    /// visible region (Realtime), and a palette is ~2 KB — the whole
    /// village's worth is one small upload.
    pub(super) fn pack_skin_palettes(
        &mut self,
        cx: &mut Cx,
        items: &[SkinnedDraw],
        stats: &mut RenderStats,
    ) {
        self.skin_joint_bases.clear();
        self.skin_morph_bases.clear();
        // Power-of-two width and height keep texel-centre uvs exact in f32;
        // capacity only grows, so a steady crowd re-uses the allocation.
        let morph_texels = |item: &SkinnedDraw| {
            if !item.palette.is_empty() && self.skin_morph_source(item.rig).is_some() { MORPH_WEIGHT_TEXELS } else { 0 }
        };
        let needed: usize = items
            .iter()
            .map(|i| i.palette.len() * crate::skin::PALETTE_TEXELS_PER_JOINT + morph_texels(i))
            .sum();
        if needed == 0 {
            self.skin_joint_bases.resize(items.len(), -1.0);
            self.skin_morph_bases.resize(items.len(), -1.0);
            return;
        }
        let rows = needed.div_ceil(JOINT_TEX_WIDTH).next_power_of_two();
        let capacity = JOINT_TEX_WIDTH * rows;
        if self.skin_palette_texels < capacity {
            self.skin_palette_tex = Some(Texture::new_with_format(
                cx,
                TextureFormat::VecRGBAf32 {
                    width: JOINT_TEX_WIDTH,
                    height: rows,
                    data: Some(vec![0.0; capacity * 4]),
                    updated: TextureUpdated::Full,
                },
            ));
            self.skin_palette_texels = capacity;
        }
        let palette_tex = self.skin_palette_tex.clone().unwrap();
        // The texture OBJECT binds per consumer; its DATA uploads at pass
        // encode, after this has finished writing every palette.
        let mut texels = palette_tex.take_vec_f32(cx);
        texels.clear();
        let (mut joint_bases, mut morph_bases) = (std::mem::take(&mut self.skin_joint_bases), std::mem::take(&mut self.skin_morph_bases));
        for item in items {
            if item.palette.is_empty() {
                joint_bases.push(-1.0);
                morph_bases.push(-1.0);
                continue;
            }
            joint_bases.push((texels.len() / 4) as f32);
            crate::skin::palette_texels(&item.palette, &mut texels);
            match self.skin_morph_source(item.rig) {
                Some(source) => {
                    morph_bases.push((texels.len() / 4) as f32);
                    texels.extend_from_slice(&item.morph_weights(source));
                }
                None => morph_bases.push(-1.0),
            }
        }
        (self.skin_joint_bases, self.skin_morph_bases) = (joint_bases, morph_bases);
        stats.skin_upload_bytes += (texels.len() * 4) as u64;
        // The texture's storage is its full capacity.
        texels.resize(self.skin_palette_texels * 4, 0.0);
        palette_tex.put_back_vec_f32(cx, texels, None);
    }

    /// The environment's IBL atlas on the skin lane's detail slot (found by
    /// name: the slot follows the mixins), and the control the surface path
    /// branches on (`ibl_lane_ctl`, a stock lane's: x the switch, y the
    /// lane's scale, z the fill from the map unless the world authors one).
    /// No environment: the call binds nothing and writes the
    /// control all zero, so the lane shades exactly as before. It does not
    /// clear the slot: after an environment is dropped the atlas bound last
    /// stays on it, unread (the switch is off) and alive, until the next
    /// environment's atlas replaces it.
    pub(super) fn bind_skin_ibl(&self, cx: &mut Cx, vars: &mut DrawVars) {
        let slot = vars.texture_slot(cx, live_id!(detail_map)).filter(|slot| *slot < vars.texture_slots.len());
        let bound = if let (Some(texture), Some(slot)) = (self.ibl_texture(), slot) {
            vars.set_texture(slot, texture);
            true
        } else {
            false
        };
        let ctl = if bound { self.ibl_lane_ctl(true) } else { [0.0; 4] };
        vars.set_uniform(cx, live_id!(ibl_ctl), &ctl);
        self.bind_ibl_probes(cx, vars);
    }

    /// Draw the skinned batch inside the already-open scene pass.
    ///
    /// GPU skinning: each rig's rest mesh is resident; every character's
    /// joint palette is packed into ONE RGBA32F texture per frame
    /// ([`Self::pack_skin_palettes`]) and blended in the vertex shader.
    /// Characters of one rig sort adjacent so they accumulate into a single
    /// draw item — the per-frame cost of a crowd is its palettes plus an
    /// instance record each, not its vertices.
    pub(super) fn draw_skinned_inner(
        &mut self,
        cx: &mut Cx3d,
        batch: SkinnedBatch,
        fog: (Vec3f, f32),
        sun: &SunLight,
        frustum: Option<&Frustum>,
        stats: &mut RenderStats,
        eye:Vec3f,
        lod_scale:f32,
    ) {
        // The lane draws through the shader variant for this frame's
        // features, and parts that cut no pixel through the one without
        // `clip` (variants.rs): a discarding pipeline costs the tile GPU its
        // hidden-surface removal for every character it draws.
        batch.skinned.draw_vars.refresh_after_reload(cx.cx);
        let held = batch.skinned.draw_vars.draw_shader_id;
        let lane = variants::ModelLane::SkinnedGpu;
        let (full, opaque) = self.lane_shaders(cx.cx, lane, held);
        let full = self.select_lane_shader(cx.cx, lane, full, held, |id| cx.draw_shader_ready_here(id));
        let opaque = opaque.filter(|id| cx.draw_shader_ready_here(*id));
        batch.skinned.draw_vars.draw_shader_id = full;
        // The eye, the sun and the fog are uniforms, written once per call:
        // the vertex stage ran out of D3D11 input registers with them on the
        // instance stream, and every character of a call shares them.
        batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(eye), &[eye.x, eye.y, eye.z]);
        self.clustered.bind(cx.cx, &mut batch.skinned.draw_vars, self.clustered_enabled);
        self.gi.bind(cx.cx, &mut batch.skinned.draw_vars);
        self.bind_output_dither(cx.cx, &mut batch.skinned.draw_vars);
        self.bind_skin_ibl(cx.cx, &mut batch.skinned.draw_vars);
        // The screen-space occlusion pack, as the model lanes take it
        // (draw_models.rs): strength 0 and unbound when the view has none.
        match &self.ssao {
            Some((texture, strength)) => {
                super::frame::bind_texture_named(cx.cx, &mut batch.skinned.draw_vars, live_id!(ssao_map), texture);
                let ctl = self.ssao_ctl(*strength);
                batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(ssao_ctl), &ctl);
            }
            None => {
                super::frame::unbind_texture_named(cx.cx, &mut batch.skinned.draw_vars, live_id!(ssao_map));
                batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(ssao_ctl), &[0.0, 0.0, 0.0, 0.0]);
            }
        }
        sun.write_uniforms(cx.cx, &mut batch.skinned.draw_vars);
        batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(light_dir), &[sun.dir.x, sun.dir.y, sun.dir.z]);
        batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(depth_clip), &[1.0]);
        batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(fog_color), &[fog.0.x, fog.0.y, fog.0.z]);
        batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(fog_density), &[fog.1]);
        // Dynamic lights are PER-CHARACTER: each looks up its own
        // precomputed grid cell (O(1), hysteresis-stable — light_grid.rs)
        // inside the draw loop below, so a villager standing under a lamp
        // holds a byte-identical block frame after frame and cannot
        // flicker. Characters sharing a cell (and rig and atlas) still
        // merge into one draw item — the append test compares uniforms.
        // The baked ground light field: characters walking through a house's
        // shadow darken (A channel gates their direct sun; RGB is never read
        // here — lamps arrive through the dl_* array).
        {
            let lm_tex = self.lightmap_texture(cx.cx);
            batch.skinned.draw_vars.set_texture(3, &lm_tex);
            // The shadow-top plane: heads clear a fence rail's shadow.
            let (top_tex, top_base, top_range) = self.lm_top_binding(cx.cx);
            batch.skinned.draw_vars.set_texture(4, &top_tex);
            {
                let csm = self.gpu_baker.csm_binding();
                Self::write_csm_uniforms(
                    cx.cx,
                    &mut batch.skinned.draw_vars,
                    &csm,
                    &lm_tex,
                    5,
                    self.shadow_debug,
                );
            }
            batch.skinned.draw_vars.set_uniform(
                cx.cx,
                live_id!(lm_top_decode),
                &[top_base, top_range, 0.0, 0.0],
            );
            batch.skinned.draw_vars.set_uniform(cx.cx, live_id!(lm_settled), &self.gpu_baker.settled_uniform());
            let (g_rect, g_world) = self.lm_ground.unwrap_or_default();
            batch.skinned.draw_vars.set_uniform(
                cx.cx,
                live_id!(lm_rect),
                &[g_rect.x, g_rect.y, g_rect.z, g_rect.w],
            );
            batch.skinned.draw_vars.set_uniform(
                cx.cx,
                live_id!(lm_world),
                &[g_world.x, g_world.y, g_world.z, g_world.w],
            );
        }
        // Palettes were packed by pack_skin_palettes BEFORE the GPU lightmap
        // ran (its skinned depth passes bind the same texture). Cloned
        // handle: the loop below needs `&mut self` for the cell lookup.
        let Some(palette_tex) = self.skin_palette_tex.clone() else {
            return;
        };

        // Cull and pick each character's level first, then draw. The batcher
        // appends only to the previous draw item, so characters of one rig and
        // level draw part-major where nothing per character is a uniform:
        // every character's first material part, then every character's
        // second. Character by character, P parts alternated geometry and a
        // crowd opened P draw items per character instead of P in all.
        let mut visible: Vec<(usize, Option<usize>, f32)> = Vec::with_capacity(batch.items.len());
        for (i, item) in batch.items.iter().enumerate() {
            if self.skin_joint_bases.get(i).is_none_or(|b| *b < 0.0) || !self.skin_rig_loaded(item.rig) {
                continue;
            }
            // Cull BEFORE packing the palette — an offscreen character then
            // costs its pose math and nothing else. Bounds come from the
            // joint spheres (posed_bounds), conservative for any pose.
            if let (Some(frustum), Some((min, max))) = (frustum, item.bounds) {
                let fur_margin = vec3f(0.05, 0.05, 0.05);
                if !frustum.geometric().intersects_obb(min-fur_margin, max+fur_margin, &item.transform) {
                    stats.skinned_culled += 1;
                    continue;
                }
            }
            let distance=crate::asset_lod::instance_distance(&item.transform,eye);
            let lod_distance=distance*lod_scale;
            let level=self.skin_lods.get(&item.rig).and_then(|levels|levels.partition_point(|(threshold,_)|*threshold<=lod_distance).checked_sub(1));
            visible.push((i, level, distance));
        }
        // Copies of one rig and level sort adjacent, then by atlas:
        // consecutive add_instance calls with unchanged geometry and textures
        // merge into one draw item.
        visible.sort_by_key(|&(i, level, _)| (batch.items[i].rig, level, batch.items[i].texture));
        let shaders = (full, opaque);
        let mut run_start = 0;
        while run_start < visible.len() {
            let (first, level, _) = visible[run_start];
            let rig = batch.items[first].rig;
            let run_end = run_start + visible[run_start..].iter().take_while(|&&(i, l, _)| batch.items[i].rig == rig && l == level).count();
            let run = &visible[run_start..run_end];
            run_start = run_end;
            let Some(at) = self.skin_rig_geometries.iter().position(|(k, _, _)| *k == rig) else {
                continue;
            };
            let lod = level.map(|n| &self.skin_lods[&rig][n].1);
            let parts = if let Some(lod) = lod { Some(&lod.materials) } else { self.skin_material_draws.get(&rig) };
            // A character's own light block (clustering off) is a uniform, and
            // its fur shells share one budget across its parts: those draw
            // character by character.
            let part_major = self.clustered_enabled && parts.is_some_and(|parts| !parts.is_empty()
                && parts.iter().all(|part| crate::material_surface::fur_params(part.surface.definition.fur).x <= 0.0));
            if part_major {
                for part in parts.unwrap() {
                    bind_skin_part(cx.cx, batch.skinned, part);
                    let triangles = cx.cx.geometries[part.geometry.geometry_id()].indices.len() / 3;
                    for &(i, _, _) in run {
                        self.bind_skin_copy(cx.cx, batch.skinned, &palette_tex, i, &batch.items[i], at, lod);
                        submit_skin_part(cx, batch.skinned, triangles, 0, part.surface.definition.alpha_mode != 0, shaders, stats);
                    }
                }
                continue;
            }
            for &(i, level, distance) in run {
                let item = &batch.items[i];
                // This character's OWN light block (cell lookup + strength
                // merge — light_grid.rs), written BEFORE the draw item opens so
                // the capture is deterministic. Characters sharing a cell (and
                // rig/atlas) still merge into one item.
                if !self.clustered_enabled {
                    let (x, z) = (item.transform.v[12], item.transform.v[14]);
                    let cell = self.stable_light_cell(0x8000_0000_0000_0000 | item.key, x, z);
                    let block = match cell {
                        Some(c) => self.light_grid.block_of(c),
                        // (-1,-1) is out of range: the empty block.
                        None => self.light_grid.block_of((-1, -1)),
                    };
                    let split = merge_transients_into_block(
                        block,
                        &self.frame_lights,
                        self.frame_baked_count..self.frame_lights.len(),
                        vec3f(x, item.transform.v[13], z),
                        &mut self.light_rank,
                        &mut self.light_block_scratch,
                    );
                    write_light_block(
                        cx.cx,
                        &mut batch.skinned.draw_vars,
                        &self.light_block_scratch,
                        split,
                    );
                }
                let lod = level.map(|n| &self.skin_lods[&rig][n].1);
                self.bind_skin_copy(cx.cx, batch.skinned, &palette_tex, i, item, at, lod);
                batch.skinned.draw_vars.geometry_id =
                    Some(lod.map_or_else(||self.skin_rig_geometries[at].1.geometry_id(),|lod|lod.geometry.geometry_id()));
                // Clamp rather than index blindly: a bad texture index would
                // otherwise panic mid-frame, and a character wearing the wrong
                // atlas is a visible bug worth surviving to see.
                if let Some(tex) = batch
                    .textures
                    .get(item.texture)
                    .or_else(|| batch.textures.first())
                {
                    batch.skinned.draw_vars.set_texture(0, tex);
                }
                if let Some(texture)=lod.and_then(|lod|lod.base_texture.as_ref()){batch.skinned.draw_vars.set_texture(0,texture);}
                let mut fur_budget = 12_000usize.min(96_000usize.saturating_sub(stats.fur_triangles));
                let materials=if let Some(lod)=lod{Some(&lod.materials)}else{self.skin_material_draws.get(&rig)};
                if let Some(parts)=materials.filter(|parts|!parts.is_empty()) {
                    for part in parts {
                        bind_skin_part(cx.cx, batch.skinned, part);
                        let triangles = cx.cx.geometries[part.geometry.geometry_id()].indices.len() / 3;
                        let shells = crate::material_surface::fur_shell_count(batch.skinned.fur.x, &item.transform, distance, triangles, &mut fur_budget);
                        submit_skin_part(cx, batch.skinned, triangles, shells, part.surface.definition.alpha_mode != 0, shaders, stats);
                    }
                } else {
                    batch.skinned.draw_vars.set_uniform(cx.cx,live_id!(msdf_ctl),&[0.0;4]);
                    batch.skinned.fur = Default::default(); batch.skinned.fur_layer.x = 0.0;
                    batch.skinned.draw_vars.set_uniform(cx.cx,live_id!(surface_on),&[0.0]);batch.skinned.fur_layer.y=0.0;batch.skinned.draw_vars.options.alpha_blend=false;batch.skinned.draw_vars.options.depth_write=true;
                    batch.skinned.draw_vars.options.cull_mode = CullMode::Back;
                    batch.skinned.draw_vars.set_uniform(cx.cx,live_id!(crown),&[0.0]);
                if batch.skinned.draw_vars.can_instance() {
                    // No material, no fur: nothing cuts a pixel.
                    batch.skinned.draw_vars.draw_shader_id = opaque.or(full);
                    let new_area = cx.add_instance(&mut batch.skinned.draw_vars);
                    stats.skinned_draws += opened_draw(&new_area);
                    if let Some(geometry) = batch.skinned.draw_vars.geometry_id {
                        stats.skinned_triangles += cx.cx.geometries[geometry].indices.len() / 3;
                    }
                    batch.skinned.draw_vars.area =
                        cx.update_area_refs(batch.skinned.draw_vars.area, new_area);
                    batch.skinned.draw_vars.draw_shader_id = full;
                }
                }
            }
        }
    }

    /// One character's own state: its instance fields (pose, palette and
    /// morph bases, ground plane), and its rig level's AO atlas and morph
    /// source, the same for every copy of that level.
    #[allow(clippy::too_many_arguments)]
    fn bind_skin_copy(&self, cx: &Cx, skinned: &mut DrawSceneSkinnedGpu, palette_tex: &Texture, i: usize, item: &SkinnedDraw, at: usize, lod: Option<&UploadedSkinRig>) {
        // Ground plane under this character, for the sun-ray-projected
        // baked-shadow sample (OnChange; the Realtime cascades need no
        // ground plane and no own-shadow bookkeeping — a character
        // simply is one more caster and receiver in the maps).
        skinned.ground_y = self.char_ground.get(i).copied().unwrap_or(0.0);
        skinned.joint_base = self.skin_joint_bases[i];
        skinned.morph_base = self.skin_morph_bases.get(i).copied().unwrap_or(-1.0);
        skinned.transform = item.transform;
        skinned.tint = item.tint;
        skinned.color_adjust_ctl = item.color_adjust;
        skinned.draw_vars.set_texture(1, palette_tex);
        // The rig's rest-pose AO atlas — per rig, so it changes exactly
        // when the geometry does and never breaks the rig batching.
        skinned.draw_vars.set_texture(2, lod.map_or(&self.skin_rig_geometries[at].2,|lod|&lod.ao_map));
        skinned.morph_ctl=Vec4f::default();
        let morph=if let Some(lod)=lod{lod.morph.as_ref()}else{self.skin_morphs.get(&item.rig)};
        // The weights were packed beside the palette (`morph_base`).
        if let Some(morph)=morph.filter(|_|skinned.morph_base>=0.0){
            skinned.morph_ctl=vec4(morph.source.width as f32,morph.source.height as f32,morph.source.vertices as f32,morph.source.targets as f32);
            if let Some(shader)=skinned.draw_vars.draw_shader_id{if let Some(slot)=cx.draw_shaders[shader.index].mapping.textures.iter().position(|t|t.id==live_id!(morph_map)){skinned.draw_vars.set_texture(slot,&morph.texture);}}
        }
    }


    /// Hysteresis-stable grid cell for a dynamic object: keeps the object's
    /// previous cell while it is still inside it plus a 1-unit margin, so
    /// dithering on a cell line never flaps its light block. `id` must be
    /// stable across frames (character key / placed-model index).
    pub(super) fn stable_light_cell(&mut self, id: u64, x: f32, z: f32) -> Option<(i32, i32)> {
        if let Some(prev) = self.light_cell_memory.get(&id) {
            if self.light_grid.cell_still_fits(*prev, x, z, 1.0) {
                return Some(*prev);
            }
        }
        let cell = self.light_grid.cell_of(x, z)?;
        self.light_cell_memory.insert(id, cell);
        Some(cell)
    }

    /// Where a character's soft shadow ROOTS, which way it points and how
    /// strong it is. ONE function owns the whole anchor policy, so the
    /// GPU-instanced quad and the CPU fallback cannot drift apart:
    ///
    /// * The ROOT — the silhouette's foot end — is the caster's own ground
    ///   contact. A shadow is attached to its caster there, and no light
    ///   direction change can detach it: leans redirect the BODY of the
    ///   shadow, never its contact.
    /// * Airborne (`h` = feet above the local ground) the root slides with
    ///   the height-driven part of the projection — anti-sun
    ///   `-sun.xz / max(sun.y, 0.2) · h`, lamp `ρ·h/(bulb−mid)` — a
    ///   jumping character's shadow moves off their feet, which is the
    ///   whole visual point of a jump shadow.
    /// * A nearby lamp claims the LEAN continuously: dominance is the
    ///   lamp's share of light at the feet (biased ×2 — a near, low light
    ///   owns the local shadow well before it strictly outshines the sky),
    ///   never a hard sun-wins threshold. The lean is the true projection
    ///   from the bulb — `ρ·(mid+h)/(bulb−mid)` — and supplies the quad's
    ///   long-axis DIRECTION; at night the sun term dies and the lamp
    ///   saturates.
    /// * The landing ground is re-sampled AT THE ROOT, so jumping beside a
    ///   slab lands the shadow on the slab.
    /// * Alpha fades and the sprite swells with height (a soft shadow weakens
    ///   and spreads with occluder distance — the M64 treatment); a
    ///   dominant lamp darkens it back and compresses it toward the root.
    ///
    /// `None` = out of shadow range, draw nothing.
    pub(super) fn character_shadow_anchor(
        &self,
        feet: Vec3f,
        receiver: &Receiver,
        sun: &SunLight,
    ) -> Option<ShadowAnchor> {
        character_shadow_anchor(feet, receiver, sun, &self.frame_lights)
    }
}

/// One material part's uniforms, raster options, geometry and textures: the
/// same for every character of a rig level, so no two characters sharing a
/// draw item can disagree about them.
fn bind_skin_part(cx: &Cx, skinned: &mut DrawSceneSkinnedGpu, part: &UploadedSkinMaterial) {
    let definition=&part.surface.definition;
    let vars=&mut skinned.draw_vars;
    if let Some(text) = definition.msdf {
        let size=part.base.allocated_size(cx).unwrap_or((0,0));
        vars.set_uniform(cx,live_id!(msdf_fill),&text.fill);
        vars.set_uniform(cx,live_id!(msdf_border),&text.border);
        vars.set_uniform(cx,live_id!(msdf_ctl),&[text.border_width,text.range,size.0 as f32,size.1 as f32]);
        vars.set_uniform(cx,live_id!(msdf_plate_cells),&text.plate_cells.unwrap_or([0.0;4]));
        vars.set_uniform(cx,live_id!(msdf_ink_alpha),&[definition.base_alpha]);
    } else { vars.set_uniform(cx,live_id!(msdf_ctl),&[0.0;4]); }
    skinned.fur = crate::material_surface::fur_params(definition.fur);
    let vars=&mut skinned.draw_vars;
    vars.set_uniform(cx,live_id!(surface_on),&[1.0]);vars.set_uniform(cx,live_id!(metallic),&[part.metallic]);vars.set_uniform(cx,live_id!(roughness),&[part.roughness]);
    vars.set_uniform(cx,live_id!(crown),&[if definition.crown{1.0}else{0.0}]);
    // Toy gloss (clear coat and rim) in the spare lane.
    skinned.fur_layer.y=definition.packed_shading();
    let vars=&mut skinned.draw_vars;
    vars.set_uniform(cx,live_id!(material_alpha),&[if definition.msdf.is_some(){1.0}else{definition.base_alpha}]);vars.set_uniform(cx,live_id!(alpha_mode),&[definition.alpha_mode as f32]);vars.set_uniform(cx,live_id!(alpha_cutoff),&[definition.alpha_cutoff]);
    vars.set_uniform(cx,live_id!(normal_scale),&[definition.normal_scale]);vars.set_uniform(cx,live_id!(occlusion_strength),&[definition.occlusion_strength]);
    vars.set_uniform(cx,live_id!(emissive),&[definition.emissive[0],definition.emissive[1],definition.emissive[2]]);vars.set_uniform(cx,live_id!(double_sided),&[if definition.double_sided{1.0}else{0.0}]);
    vars.options.alpha_blend=definition.alpha_mode==2;vars.options.depth_write=definition.alpha_mode!=2;
    vars.options.cull_mode = if definition.double_sided { CullMode::None } else { CullMode::Back };
    vars.geometry_id=Some(part.geometry.geometry_id());
    vars.set_texture(0,&part.base);
    if let Some(shader)=vars.draw_shader_id {
        for(name,texture)in [(live_id!(orm_map),&part.orm),(live_id!(normal_map),&part.surface.normal),(live_id!(emissive_map),&part.surface.emissive)] {
            if let Some(slot)=cx.draw_shaders[shader.index].mapping.textures.iter().position(|t|t.id==name){vars.set_texture(slot,texture);}
        }
        // Occlusion rides the ORM's red: this slot keeps the
        // frame's cookie atlas (`clustered.bind` above), the
        // ORM standing in while none is bound yet.
        if let Some(slot)=cx.draw_shaders[shader.index].mapping.textures.iter().position(|t|t.id==live_id!(cookie_atlas)).filter(|slot|vars.texture_slots[*slot].is_none()){vars.set_texture(slot,&part.orm);}
    }
}

/// Submit the bound part for the bound character: its base layer, and its
/// `shells` fur shells. The base layer of an unmasked material never cuts a
/// pixel (fur_mask is 1 on layer 0) and draws through the `opaque` variant;
/// fur shells and masked or blended parts (`cuts`) keep the stock pipeline.
fn submit_skin_part(cx: &mut Cx3d, skinned: &mut DrawSceneSkinnedGpu, triangles: usize, shells: usize, cuts: bool,
    (full, opaque): (Option<DrawShaderId>, Option<DrawShaderId>), stats: &mut RenderStats,
) {
    if !skinned.draw_vars.can_instance() { return; }
    for layer in 0..=shells {
        skinned.fur_layer.x = layer as f32 / shells.max(1) as f32;
        skinned.draw_vars.draw_shader_id = if layer == 0 && !cuts { opaque.or(full) } else { full };
        let area = cx.add_instance(&mut skinned.draw_vars);
        stats.skinned_draws += opened_draw(&area);
        skinned.draw_vars.area = cx.update_area_refs(skinned.draw_vars.area, area);
    }
    stats.skinned_triangles += triangles;
    skinned.draw_vars.draw_shader_id = full;
    stats.fur_triangles += shells * triangles;
    skinned.fur_layer.x = 0.0;
}

/// A submission's share of `RenderStats::skinned_draws`: one when it opened a
/// draw item (its instances start the item), none when an open item took it in.
fn opened_draw(area: &Area) -> u64 {
    match area {
        Area::Instance(instance) if instance.instance_offset == 0 => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_draw::makepad_platform::makepad_script::script_eval;
    use makepad_render_material::ibl::EnvMap;
    use makepad_scene::{Environment, Ibl, IblSource, TextureRef};

    #[test]
    fn skinned_morph_blends_on_the_joint_clock_for_color_and_depth() {
        let bytes = crate::asset_morph::tests::fixture(true, false);
        let mut model = crate::skin::SkinnedModel::parse_glb_validated(&bytes).unwrap();
        let source = crate::asset_morph::AssetMorph::parse(&bytes, true).unwrap().unwrap();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        assert!(renderer.skin_morph_pose(2).is_none());
        renderer.skin_morphs.insert(2, source.upload(&mut cx));
        let mut pose = renderer.skin_morph_pose(2).unwrap();
        let clip = &mut model.clips[0];
        clip.duration = 2.; // The last weight key is at one second.
        pose.play(clip, 1.5, true, 0.);
        assert_eq!(pose.weights[0], 0.25);
        pose.play(clip, 1.5, true, 0.5);
        assert_eq!(pose.weights[0], 0.625);
        let item = SkinnedDraw::new(1, 2, Mat4f::default())
            .with_sampled_pose(Vec::new().into(), Some(pose.weights.into()));
        let morph = &renderer.skin_morphs[&2];
        let visible = item.morph_weights(&morph.source);
        let depth = item.clone().morph_weights(&morph.source);
        assert_eq!(visible, pose.weights);
        assert_eq!(morph.depth(depth).weights[0].x, visible[0]);
        pose.play(clip, 2.5, true, 1.);
        assert_eq!(pose.weights[0], 0.5);
        pose.play(clip, 2.5, false, 1.);
        assert_eq!(pose.weights[0], 1.);
        pose.play(clip, -0.5, true, 1.);
        assert_eq!(pose.weights[0], 1.);
        let simple = item.with_morph_time(Some(clip.name.clone()), 0.75, true);
        assert_eq!(simple.morph_weights(&morph.source)[0], 0.75);
    }

    /// A morphing character's weights ride the joint palette texture right
    /// after its joints (`morph_base`), not its instance record; a rig with
    /// no morph source packs none.
    #[test]
    fn morph_weights_pack_beside_the_joint_palette() {
        let bytes = crate::asset_morph::tests::fixture(true, false);
        let source = crate::asset_morph::AssetMorph::parse(&bytes, true).unwrap().unwrap();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        renderer.skin_morphs.insert(2, source.upload(&mut cx));
        let mut weights = [0.0f32; 32];
        (weights[0], weights[31]) = (0.5, 0.25);
        let joints: Vec<Mat4f> = vec![Mat4f::identity(); 2];
        let items = [
            SkinnedDraw::new(1, 2, Mat4f::identity()).with_sampled_pose(joints.clone().into(), Some(weights.into())),
            SkinnedDraw::new(3, 4, Mat4f::identity()).with_sampled_pose(joints.into(), None),
        ];
        renderer.pack_skin_palettes(&mut cx, &items, &mut RenderStats::default());
        let joint_texels = 2.0 * crate::skin::PALETTE_TEXELS_PER_JOINT as f32;
        assert_eq!(renderer.skin_joint_bases, [0.0, joint_texels + MORPH_WEIGHT_TEXELS as f32]);
        assert_eq!(renderer.skin_morph_bases, [joint_texels, -1.0]);
        let texels = renderer.skin_palette_tex.as_ref().unwrap().take_vec_f32(&mut cx);
        let at = joint_texels as usize * 4;
        assert_eq!(texels[at..at + 32], weights);
    }

    #[test]
    fn skin_parts_share_images_but_keep_their_own_geometry_and_factors() {
        use crate::material_surface::PreparedSurface;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let rest = crate::skin::SkinRestGpu {
            vertices: vec![0.0; 3 * crate::skin::SKIN_GPU_VERTEX_FLOATS], indices: vec![0, 1, 2],
            source: Vec::new(), ao_size: 1, ao_pixels: vec![255], source_hash: 0,
        };
        let mut budget = 1024;
        let surface = PreparedSurface::prepare(Default::default(), &mut budget).unwrap();
        let part = |roughness| crate::skin::PreparedSkinPart {
            vertices: rest.vertices.clone(), indices: rest.indices.clone(),
            base: surface.emissive.clone(), orm: surface.occlusion.clone(), surface: surface.clone(),
            metallic: 0., roughness,
        };
        let parts = vec![part(0.25), part(0.75)];
        let rig = UploadedSkinRig::upload_with_materials(&mut cx, rest, parts);
        let (a, b) = (&rig.materials[0], &rig.materials[1]);
        assert_eq!(a.base.texture_id(), b.base.texture_id());
        assert_eq!(a.orm.texture_id(), b.orm.texture_id());
        assert_eq!(a.surface.normal.texture_id(), b.surface.normal.texture_id());
        assert_ne!(a.surface.normal.texture_id(), b.orm.texture_id());
        assert!(!std::rc::Rc::ptr_eq(&a.geometry, &b.geometry));
        assert_eq!((a.roughness, b.roughness), (0.25, 0.75));
    }

    /// Characters of one rig and level draw part-major: every character's
    /// first material part, then every character's second. Three characters
    /// wearing two parts are two draw items, not two per character.
    #[test]
    fn a_crowd_of_one_rig_is_one_draw_item_per_material_part() {
        use crate::material_surface::PreparedSurface;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut skin = cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            DrawSceneSkinnedGpu::script_new_with_default(vm)
        });
        let rest = crate::skin::SkinRestGpu {
            vertices: vec![0.0; 3 * crate::skin::SKIN_GPU_VERTEX_FLOATS], indices: vec![0, 1, 2],
            source: Vec::new(), ao_size: 1, ao_pixels: vec![255], source_hash: 0,
        };
        let mut budget = 1024;
        let surface = PreparedSurface::prepare(Default::default(), &mut budget).unwrap();
        let part = |roughness| crate::skin::PreparedSkinPart {
            vertices: rest.vertices.clone(), indices: rest.indices.clone(),
            base: surface.emissive.clone(), orm: surface.occlusion.clone(), surface: surface.clone(),
            metallic: 0., roughness,
        };
        let materials = vec![part(0.25), part(0.75)];
        let rig = UploadedSkinRig::upload_with_materials(&mut cx, rest, materials);
        let parts: Vec<_> = rig.materials.iter().map(|m| m.geometry.geometry_id()).collect();
        let mut renderer = Renderer::default();
        renderer.set_clustered_lighting(true);
        renderer.install_uploaded_skin_rig(2, rig);
        let joints: Vec<Mat4f> = vec![Mat4f::identity(); 2];
        let items: Vec<_> = (0..3u64).map(|key| {
            let mut transform = Mat4f::identity();
            transform.v[12] = key as f32;
            SkinnedDraw::new(key, 2, transform).with_sampled_pose(joints.clone().into(), None)
        }).collect();
        let mut stats = RenderStats::default();
        renderer.pack_skin_palettes(&mut cx, &items, &mut stats);

        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&pass, Some(1.0));
        list.begin_always(&mut draw);
        let mut cx3d = Cx3d::new(&mut draw);
        let batch = SkinnedBatch { skinned: &mut skin, textures: Vec::new(), items };
        renderer.draw_skinned_inner(&mut cx3d, batch, (Vec3f::default(), 0.0), &SunLight::default(), None, &mut stats, Vec3f::default(), 1.0);
        let drawn = &cx3d.draw_lists[list.id()].draw_items;
        for (index, geometry) in parts.iter().enumerate() {
            let calls: Vec<usize> = (0..drawn.len()).filter_map(|i| {
                let call = drawn[i].draw_call().filter(|call| call.geometry_id == Some(*geometry))?;
                Some(drawn[i].instances.as_ref().unwrap().len() / call.total_instance_slots)
            }).collect();
            assert_eq!(calls, [3], "part {index}: one item of three characters");
        }
        assert_eq!(stats.skinned_draws, 2);
        list.end(&mut draw);
        draw.end_pass(&pass);
    }

    #[test]
    fn retiring_a_skin_rig_releases_its_layers_but_preserves_a_fork() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let upload = |cx: &mut Cx| UploadedSkinRig::upload(cx, crate::skin::SkinRestGpu {
            vertices: vec![0.0; 3 * crate::skin::SKIN_GPU_VERTEX_FLOATS], indices: vec![0, 1, 2],
            source: Vec::new(), ao_size: 1, ao_pixels: vec![255], source_hash: 0,
        });
        let mut renderer = Renderer::default();
        let first = upload(&mut cx).with_prepared_sdf(&mut cx, None).with_morph(&mut cx, Some(crate::asset_morph::AssetMorph {
            targets: 1, vertices: 3, width: 6, height: 1, pixels: vec![0.; 24],
            defaults: [0.; 32], clips: Vec::new(), extent: 0.0,
        }));
        let geometry = std::rc::Rc::downgrade(&first.geometry);
        renderer.install_uploaded_skin_rig(2, first);
        renderer.install_uploaded_skin_rig(3, upload(&mut cx));
        renderer.sdf_atlas_tex.extend([(2, None), (3, None)]);
        let fork = renderer.fork_scene_for_review();
        let revision = renderer.model_asset_revision();
        assert!(renderer.unload_skin_rig(2));
        assert!(!renderer.unload_skin_rig(2));
        assert_eq!(renderer.model_asset_revision(), revision + 1);
        assert!(!renderer.skin_rig_loaded(2) && renderer.skin_rig_loaded(3));
        assert!(!renderer.skin_material_draws.contains_key(&2));
        assert!(!renderer.skin_lods.contains_key(&2) && !renderer.skin_morphs.contains_key(&2));
        assert!(!renderer.skin_prepared_sdf.contains_key(&2));
        assert_eq!(renderer.sdf_atlas_tex.len(), 1);
        assert_eq!(renderer.sdf_atlas_tex[0].0, 3);
        renderer.install_uploaded_skin_rig(2, upload(&mut cx));
        assert!(renderer.skin_rig_loaded(2) && !renderer.skin_morphs.contains_key(&2));
        assert!(fork.skin_rig_loaded(2) && fork.skin_morphs.contains_key(&2));
        assert!(geometry.upgrade().is_some());
        drop(fork);
        assert!(geometry.upgrade().is_none());
    }

    /// What `draw_skinned_inner` binds for the environment
    /// (`bind_skin_ibl`): under a bound one the skin draw carries the
    /// frame's IBL lane texture on its `detail_map` slot and `ibl_ctl.x` is
    /// 1, with the lane's control beside it (y the scale, z the fill
    /// switch: neutral here, no draw has resolved a lane; their values are
    /// renderer/stock_ibl.rs's tests); with none, never bound or dropped
    /// again, the whole control is zero and the surface path keeps its
    /// hemisphere. The rig is the crate's own registration
    /// (`crate::script_mod`), as in `shaders::skin_ibl_tests`.
    #[test]
    fn the_skin_draw_carries_the_atlas_and_the_flag_only_under_an_environment() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut skin = cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            let skin = DrawSceneSkinnedGpu::script_new_with_default(vm);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
            skin
        });
        skin.draw_vars.ensure_compiled(&mut cx);
        let shader = skin.draw_vars.draw_shader_id.expect("registered skin shader");
        let slot = cx.draw_shaders[shader.index].mapping.textures.iter().position(|t| t.id == live_id!(detail_map)).expect("the IBL atlas slot");
        let flag = |cx: &Cx, skin: &DrawSceneSkinnedGpu| {
            let (offset, slots) = skin.draw_vars.uniform_range(cx, live_id!(ibl_ctl)).expect("the ibl_ctl uniform");
            skin.draw_vars.dyn_uniforms[offset..offset + slots].to_vec()
        };

        let mut renderer = Renderer::default();
        renderer.bind_skin_ibl(&mut cx, &mut skin.draw_vars);
        assert!(skin.draw_vars.texture_slots[slot].is_none(), "no environment: nothing bound");
        assert_eq!(flag(&cx, &skin), [0.0; 4], "no environment: the flag off");

        // A closed pool prepares on the spot: the call binds the texture.
        cx.use_closed_task_pool();
        renderer.register_environment(TextureRef(1), std::sync::Arc::new(EnvMap::constant(16, [0.25; 3])));
        let env = Environment { ibl: Some(Ibl { key_reflection: makepad_scene::KeyReflection::Light, source: IblSource::Hdri(TextureRef(1)), intensity: 1.0, rotation_deg: 0.0 }), ..Default::default() };
        renderer.resolve_ibl(&mut cx, &env);
        let lane = renderer.ibl_texture().expect("premise: the environment is bound").texture_id();
        renderer.bind_skin_ibl(&mut cx, &mut skin.draw_vars);
        assert_eq!(skin.draw_vars.texture_slots[slot].as_ref().map(|t| t.texture_id()), Some(lane), "an environment: its lane texture on the detail slot");
        assert_eq!(flag(&cx, &skin), [1.0, 1.0, 1.0, 0.0], "an environment: the flag on, the map's own scale and its fill until a draw resolves the lane");
        for numbered in 0..=5 {
            assert!(skin.draw_vars.texture_slots[numbered].is_none(), "slot {numbered} is not the atlas's");
        }

        // The world names no environment any more: the next call turns the
        // surface path back to the hemisphere.
        renderer.resolve_ibl(&mut cx, &Environment::default());
        assert!(renderer.ibl_texture().is_none(), "premise: the environment is dropped");
        renderer.bind_skin_ibl(&mut cx, &mut skin.draw_vars);
        assert_eq!(flag(&cx, &skin), [0.0; 4], "the environment dropped: the flag off again");
    }
}
