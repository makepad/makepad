//! Evaluation and portable metadata assembly stay on the authoring worker.
use crate::{Document,Result,Error,mesh,CompiledModel,PrimitiveSource,Attachment,LightKind,Transform,transform::*};
use makepad_gltf::*;
use std::collections::BTreeMap;

pub(crate) fn f32_value(v:f64)->Result<f32>{let f=v as f32;if f.is_finite(){Ok(f)}else{Err(Error::Invalid("authoring export exceeds render precision"))}}
fn trs(t:Transform)->Result<GlbTransform>{t.validate()?;Ok(GlbTransform{
    translation:[f32_value(t.translation[0])?,f32_value(t.translation[1])?,f32_value(t.translation[2])?],
    rotation:[f32_value(t.rotation[0])?,f32_value(t.rotation[1])?,f32_value(t.rotation[2])?,f32_value(t.rotation[3])?],
    scale:[f32_value(t.scale[0])?,f32_value(t.scale[1])?,f32_value(t.scale[2])?]})}
fn attachment(a:&Attachment,names:&BTreeMap<String,usize>)->Result<GlbAttachment>{match a{
    Attachment::Root=>Ok(GlbAttachment::Root),Attachment::Joint(j)=>Ok(GlbAttachment::Joint(*j as usize)),
    Attachment::Object(n)=>Ok(GlbAttachment::Object(*names.get(n).ok_or_else(||Error::MissingObject(n.clone()))?))}}

impl Document {
    pub fn compile(&self,cancelled:Option<&dyn Fn()->bool>)->Result<CompiledModel>{
        self.compile_view(cancelled,false,None)
    }
    /// Reuse unchanged static mesh parts, tangents and encoded surface images
    /// from a previous compile on this worker. Scene metadata and the GLB are
    /// assembled afresh in their original order, including newly added LODs.
    pub fn compile_with_cache(&self,cache:&mut crate::CompileCache,cancelled:Option<&dyn Fn()->bool>)->Result<CompiledModel>{
        self.compile_view(cancelled,false,Some(cache))
    }
    /// Compile a static draft at the current editable head. Geometry, materials,
    /// shape-key weights and rest-pose lights are visible before binding is done.
    /// The derived GLB deliberately omits skin/animation, wheel connections,
    /// sockets, collision and delivery LODs; it is not a publication product.
    /// Source state, history and completion checks in `compile` are unchanged.
    pub fn compile_preview(&self,cancelled:Option<&dyn Fn()->bool>)->Result<CompiledModel>{
        self.compile_view(cancelled,true,None)
    }
    fn compile_view(&self,cancelled:Option<&dyn Fn()->bool>,preview:bool,cache:Option<&mut crate::CompileCache>)->Result<CompiledModel>{
        // The skin exporter binds every primitive of the model. A rigid object has no joint weights.
        if !preview && self.skeleton().is_some() {
            if let Some((name, _)) = self.geometries().find(|(_, g)| matches!(g, crate::ObjectGeometry::Baked(_))) {
                return Err(Error::Mesh(mesh::MeshError::InvalidInput(format!("cannot skin '{name}': the object is baked"))));
            }
        }
        if !preview&&self.soft_body().is_none()&&self.scene().is_empty()&&self.rig().morphs.is_empty(){return self.compile_evaluated(cancelled,cache,None);}
        let evaluation_timer=crate::build_detail::CompileTimer::new(crate::build_detail::CompilePhase::Evaluation);
        let mut ctx=mesh::Context::new(self.limits().mesh.clone(),cancelled);
        ctx.checkpoint(1)?;
        self.scene().validate(&self.state,self.limits(),&mut ctx)?;
        crate::soft_body::validate(&self.state,self.limits(),&mut ctx)?;
        let yaw=if preview{None}else{vehicle_frame(self)?.and_then(|f|f.yaw)};
        let cached=self.scene().evaluated_meshes(&self.state,&mut ctx)?;
        let size=cached.values().map(|m|m.memory_bytes()).sum::<usize>();
        let mut evaluated=self.evaluation_copy(size.saturating_mul(3))?;
        // Source binding is validated above in authored object space. The
        // evaluation copy bakes those transforms for skin export; attach the
        // immutable original metadata after that derived product is complete.
        evaluated.state.soft_body=None;
        if preview{prepare_preview_metadata(&mut evaluated,&mut ctx)?;}
        let mut objects=BTreeMap::new();let mut bounds=[[f64::INFINITY;3],[f64::NEG_INFINITY;3]];
        for (name,_) in self.objects(){
            ctx.checkpoint(1)?;
            let mut mesh=(**cached.get(name).ok_or_else(||Error::MissingObject(name.into()))?).clone();
            let source=crate::morph_export::source(self,name)?;
            for morph in self.rig().morphs.values().filter(|m|m.object==source){if crate::rig_control::topology(&mesh)!=morph.topology{return Err(Error::Invalid("modifier changed shape key topology; bake modifiers before authoring shape keys"));}}
            for ((object,vertex),color) in &self.surface().vertex_colors{if object==source&&source!=name{evaluated.state.surface.vertex_colors.insert((name.into(),*vertex),*color);}}

            let world=self.scene().world_matrix(name)?;
            for vertex in mesh.vertices(){ctx.checkpoint(1)?;let mut position=vertex.position;for morph in self.rig().morphs.values().filter(|m|m.object==source){if let Some(delta)=morph.deltas.get(&vertex.id){position=add(position,mul(*delta,morph.weight));}}let p=transform_point(world,position);let p=yaw.map_or(p,|q|quat_rotate(q,p));for d in 0..3{bounds[0][d]=bounds[0][d].min(p[d]);bounds[1][d]=bounds[1][d].max(p[d]);}}
            if preview{
                let weights=mesh.vertices().iter().filter(|v|!v.weights.is_empty()).map(|v|(v.id,Vec::new())).collect::<Vec<_>>();
                if !weights.is_empty(){mesh.set_weights_bulk(&weights,&mut ctx)?;}
            }else if self.skeleton().is_some(){
                let ids=mesh.vertices().iter().map(|v|v.id).collect::<Vec<_>>();mesh.transform(&ids,world,&mut ctx)?;
            }
            objects.insert(name.into(),mesh);
        }
        // Interpolate painted attributes onto newly generated modifier vertices.
        evaluated.state.surface.reconcile_objects(&self.state.objects,&objects,self.limits(),&mut ctx)?;
        evaluated.state.objects=objects.into_iter().map(|(n, m)| (n, m.into())).collect();
        for (name, geometry) in self.geometries() {
            let crate::ObjectGeometry::Baked(mesh) = geometry else { continue };
            let world = self.scene().world_matrix(name)?;
            for vertex in &mesh.positions {
                ctx.checkpoint(1)?;
                let p = transform_point(world, vertex.map(f64::from));
                let p = yaw.map_or(p, |q| quat_rotate(q, p));
                for d in 0..3 { bounds[0][d] = bounds[0][d].min(p[d]); bounds[1][d] = bounds[1][d].max(p[d]); }
            }
            evaluated.state.objects.insert(name.into(), geometry.clone());
        }
        drop(cached);
        let delivery=crate::delivery::expand(&mut evaluated,&mut ctx,cancelled)?;
        drop(evaluation_timer);
        let mut product=evaluated.compile_evaluated(cancelled,cache,Some(&delivery))?;
        let _assembly_timer=crate::build_detail::CompileTimer::new(crate::build_detail::CompilePhase::GlbAssembly);
        if !preview {if let Some(metadata)=self.soft_body(){
            product.glb=augment_glb_soft_body(&product.glb,metadata).map_err(|_|Error::Invalid("soft-body GLB metadata"))?;
        }}
        for i in 0..2{for d in 0..3{product.bounds[i][d]=f32_value(bounds[i][d])?;}}
        Ok(product)
    }
}

fn prepare_preview_metadata(doc:&mut Document,ctx:&mut mesh::Context<'_>)->Result<()> {
    let rests=doc.skeleton().map(|s|doc.rig().global_rest(s)).transpose()?.unwrap_or_default();
    for light in doc.state.scene.emitters.values_mut(){
        ctx.checkpoint(1)?;
        if let Attachment::Joint(joint)=light.attachment{
            let rest=*rests.get(joint as usize).ok_or(Error::Invalid("draft light joint"))?;
            let world=matrix_mul(rest,light.transform.matrix()?);
            // Punctual lights have a point and normalized -Z direction, so this
            // preserves their visible rest placement even with sheared ancestry.
            light.transform=Transform{translation:transform_point(world,[0.;3]),
                rotation:quat_from_to([0.,0.,-1.],transform_vector(world,[0.,0.,-1.]))?,scale:[1.;3]};
            light.attachment=Attachment::Root;
        }
    }
    doc.state.skeleton=None;
    doc.state.clips.clear();
    let morphs=std::mem::take(&mut doc.state.rig.morphs);
    doc.state.rig=crate::RigState{morphs,..Default::default()};
    doc.state.scene.wheels.clear();
    doc.state.scene.sockets.clear();
    doc.state.scene.colliders.clear();
    doc.state.scene.lods.clear();
    Ok(())
}

pub(crate) fn finish(doc:&Document,glb:Vec<u8>,primitives:&[PrimitiveSource],delivery:Option<&crate::delivery::LodDelivery>,ctx:&mut mesh::Context<'_>)->Result<Vec<u8>>{
    if doc.scene().is_empty()&&doc.rig().is_empty(){return Ok(glb);}
    let scene=doc.scene();let names=doc.geometries().enumerate().map(|(i,(n,_))|(n.to_string(),i)).collect::<BTreeMap<_,_>>();
    let mut export=GlbAuthoring::default();
    export.copyright=scene.humanoid_source.map(|source|source.credits().into());
    let frame=vehicle_frame(doc)?;let yaw=frame.as_ref().and_then(|f|f.yaw);
    // A vehicle laid out facing another way is turned to face +Z at its
    // roots: every node below, its wheels too, follows its root.
    let face=|t:Transform|match yaw{Some(q)=>Transform{translation:quat_rotate(q,t.translation),rotation:quat_mul(q,t.rotation),scale:t.scale},None=>t};
    for (name,_) in doc.geometries(){
        ctx.checkpoint(1)?;let mut node=scene.nodes.get(name).cloned().unwrap_or_default();
        if node.parent.is_none(){node.transform=face(node.transform);}
        let mut extras=std::collections::HashMap::new();
        if scene.paint.contains(name){extras.insert("MAKEPAD_paint".into(),JsonValue::Bool(true));}
        let collision_mesh=match crate::delivery::collision(doc,name,ctx)?{
            Some(crate::delivery::Collision::Shape(value))=>{extras.insert("MAKEPAD_collision".into(),value);None},
            Some(crate::delivery::Collision::Mesh(mesh))=>Some(mesh),None=>None,
        };
        if let Some(wheel)=scene.wheels.get(name){
            if !primitives.iter().any(|p|p.object==name){return Err(Error::Invalid("vehicle wheel object has no exported geometry"));}
            let vector=|values:[f64;3]|->Result<JsonValue>{Ok(JsonValue::Array(values.into_iter().map(|v|f32_value(v).map(|v|JsonValue::F64(v as f64))).collect::<Result<_>>()?))};
            extras.insert("kind".into(),JsonValue::String("vehicle_wheel".into()));
            let connection=frame.as_ref().and_then(|f|f.connections.get(name)).unwrap_or(&wheel.connection);
            extras.insert("connection".into(),JsonValue::String(connection.clone()));
            extras.insert("pivot".into(),vector(wheel.pivot)?);
            extras.insert("anchor".into(),vector({let a=transform_point(scene.world_matrix(name)?,wheel.pivot);yaw.map_or(a,|q|quat_rotate(q,a))})?);
            extras.insert("radius".into(),JsonValue::F64(f32_value(wheel.radius)? as f64));
            extras.insert("width".into(),JsonValue::F64(f32_value(wheel.width)? as f64));
            if let Some(visual)=wheel.visual{
                extras.insert("visual".into(),JsonValue::Object([
                    ("steer_gain".into(),JsonValue::F64(visual.steer_gain)),
                    ("steer_max".into(),JsonValue::F64(visual.steer_max)),
                    ("compression".into(),JsonValue::F64(visual.compression)),
                    ("droop".into(),JsonValue::F64(visual.droop)),
                ].into_iter().collect()));
            }
        }
        export.objects.push(GlbAuthoringObject{name:name.into(),parent:node.parent.as_ref().map(|n|names.get(n).copied().ok_or_else(||Error::MissingObject(n.clone()))).transpose()?,
            transform:trs(node.transform)?,primitives:primitives.iter().enumerate().filter_map(|(i,p)|(p.object==name).then_some(i)).collect(),extras:(!extras.is_empty()).then_some(JsonValue::Object(extras)),collision_mesh,lods:Vec::new(),lod_distances:Vec::new()});
    }
    if let Some(delivery)=delivery{for(name,outcomes)in &delivery.levels{
        let base=*names.get(name).ok_or(Error::Invalid("LOD base object"))?;
        for(level,(outcome,options))in outcomes.iter().zip(&scene.lods[name]).enumerate(){
            let target=match outcome{
                crate::delivery::LodGeometry::Derived(name)=>*names.get(name).ok_or(Error::Invalid("LOD geometry absent"))?,
                crate::delivery::LodGeometry::Previous(name)=>{
                    let source=*names.get(name).ok_or(Error::Invalid("LOD previous geometry absent"))?;
                    let mut node=export.objects[base].clone();node.name=format!("{name}__repeat_{level}");node.parent=None;node.extras=None;node.collision_mesh=None;node.lods.clear();node.lod_distances.clear();node.primitives=export.objects[source].primitives.clone();
                    let target=export.objects.len();export.objects.push(node);target
                },
                crate::delivery::LodGeometry::Empty=>{
                    let mut node=export.objects[base].clone();node.name=format!("{name}__empty_{level}");node.parent=None;node.extras=None;node.collision_mesh=None;node.lods.clear();node.lod_distances.clear();node.primitives.clear();
                    let target=export.objects.len();export.objects.push(node);target
                },
            };
            if scene.paint.contains(name) {
                export.objects[target].extras=Some(JsonValue::Object([("MAKEPAD_paint".into(),JsonValue::Bool(true))].into()));
            }
            export.objects[base].lods.push(target);export.objects[base].lod_distances.push(f32_value(options.distance)?);
        }
    }}
    for light in scene.emitters.values(){
        ctx.checkpoint(1)?;export.lights.push(GlbPunctualLight{name:light.name.clone(),attachment:attachment(&light.attachment,&names)?,transform:trs(if light.attachment==Attachment::Root{face(light.transform)}else{light.transform})?,
            kind:match light.kind{LightKind::Point=>GlbPunctualKind::Point,LightKind::Spot{inner,outer}=>GlbPunctualKind::Spot{inner:f32_value(inner)?,outer:f32_value(outer)?}},
            color:[f32_value(light.color[0])?,f32_value(light.color[1])?,f32_value(light.color[2])?],intensity:f32_value(light.intensity)?,range:f32_value(light.range)?});
    }
    for socket in scene.sockets.values(){export.sockets.push(GlbSocket{name:socket.name.clone(),attachment:attachment(&socket.attachment,&names)?,transform:trs(if socket.attachment==Attachment::Root{face(socket.transform)}else{socket.transform})?});}
    if let Some(skeleton)=doc.skeleton(){
        let globals=doc.rig().global_rest(skeleton)?;
        for (i,world) in globals.iter().enumerate(){let inverse=inverse(*world)?;let mut ibm=[0f32;16];for row in 0..4{for col in 0..4{ibm[col*4+row]=f32_value(inverse[row][col])?;}}
            export.rests.push(GlbBoneRest{transform:trs(doc.rig().local_rest(skeleton,i)?)?,inverse_bind:ibm});
        }
    }
    ctx.checkpoint(glb.len() as u64)?;
    let glb=augment_glb_authoring(&glb,&export).map_err(|_|Error::Invalid("authoring GLB augmentation"))?;
    Ok(glb)
}

/// How an exported vehicle is turned and which corner each wheel is.
pub(crate) struct VehicleFrame {
    /// The turn about Y that brings the authored front (the front axle's
    /// middle, ahead of the rear axle's) onto +Z; None when it already faces +Z.
    yaw:Option<Quaternion>,
    /// Each wheel object's connection as its place says: left is +X once
    /// the car faces +Z, front is the axle ahead. A left/right swap in the
    /// bindings is corrected rather than refused.
    connections:BTreeMap<String,String>,
}

/// The vehicle frame from the wheel layout alone, whatever axis the model
/// was built along: forward runs from the rear axle's middle to the front
/// axle's (the bindings say which pair is which), left is up x forward.
/// Refused only when the layout has no frame: the two axles on top of each
/// other, or an axle whose two wheels share a side.
pub(crate) fn vehicle_frame(doc:&Document)->Result<Option<VehicleFrame>> {
    let wheels:Vec<_>=doc.scene().wheels.iter().filter(|(_,w)|crate::VEHICLE_WHEEL_CONNECTIONS.contains(&w.connection.as_str())).collect();
    if wheels.is_empty(){return Ok(None);}
    // A two-wheeler (a motorbike): one front and one rear wheel, both on the
    // centreline; they keep the left slots, which is what a bike reads.
    let fronts=wheels.iter().filter(|(_,w)|w.connection.contains("front")).count();
    if wheels.len()==2&&fronts==1{
        if doc.skeleton().is_some(){return Err(Error::Invalid("vehicle wheels require rigid objects, not a skinned asset"));}
        let mut at=[[0.;3];2];
        let mut connections=BTreeMap::new();
        for (object,wheel) in &wheels {
            let front=wheel.connection.contains("front");
            at[if front{0}else{1}]=transform_point(doc.scene().world_matrix(object)?,wheel.pivot);
            connections.insert((*object).clone(),if front{"wheel_front_left"}else{"wheel_rear_left"}.to_string());
        }
        let forward=normalized([at[0][0]-at[1][0],0.,at[0][2]-at[1][2]]).map_err(|_|Error::Invalid("vehicle wheels: the front wheel must stand apart from the rear wheel"))?;
        let yaw=(dot(forward,[0.,0.,1.])<1.-1e-12).then(||quat_from_to(forward,[0.,0.,1.])).transpose()?;
        return Ok(Some(VehicleFrame{yaw,connections}));
    }
    if wheels.len()!=4{return Err(Error::Invalid("vehicle export requires all four wheel connections (a motorbike: one front and one rear)"));}
    if doc.skeleton().is_some(){return Err(Error::Invalid("vehicle wheels require rigid objects, not a skinned asset"));}
    let mut placed=Vec::new();
    for (object,wheel) in wheels {
        placed.push((object.clone(),wheel.connection.contains("front"),transform_point(doc.scene().world_matrix(object)?,wheel.pivot)));
    }
    let middle=|front:bool|{let pair:Vec<_>=placed.iter().filter(|w|w.1==front).map(|w|w.2).collect();mul(add(pair[0],pair[1]),0.5)};
    let (front,rear)=(middle(true),middle(false));
    let ahead=[front[0]-rear[0],0.,front[2]-rear[2]];
    let forward=normalized(ahead).map_err(|_|Error::Invalid("vehicle wheels: the front axle must stand apart from the rear axle"))?;
    let left=cross([0.,1.,0.],forward);
    let centre=mul(add(front,rear),0.5);
    let mut connections=BTreeMap::new();
    for (object,is_front,at) in &placed {
        let along=dot(sub(*at,centre),forward);
        if (along>0.)!=*is_front||along.abs()<1e-4{return Err(Error::Invalid("vehicle wheels: both front wheels must be ahead of both rear wheels"));}
        let side=dot(sub(*at,if *is_front{front}else{rear}),left);
        if side.abs()<1e-4{return Err(Error::Invalid("vehicle wheels: the two wheels of an axle must stand on either side"));}
        connections.insert(object.clone(),format!("wheel_{}_{}",if *is_front{"front"}else{"rear"},if side>0.{"left"}else{"right"}));
    }
    if connections.values().collect::<std::collections::BTreeSet<_>>().len()!=4{return Err(Error::Invalid("vehicle wheels: the two wheels of an axle must stand on either side"));}
    let yaw=(dot(forward,[0.,0.,1.])<1.-1e-12).then(||quat_from_to(forward,[0.,0.,1.])).transpose()?;
    Ok(Some(VehicleFrame{yaw,connections}))
}
