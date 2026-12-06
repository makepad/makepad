// Port of box3d/test/test_determinism.c + the scenario scaffolding from
// box3d/shared/determinism.c and box3d/shared/human.c (falling ragdolls on a
// grid mesh + torus mesh).
//
// DEVIATION from C: the C test compares the settled world hash against a
// hard-coded EXPECTED_HASH (0x50313037 float build) captured from the C
// binary. The Rust port preserves the C float operation order but cannot
// promise bit-equality with a C build (different IEEE remainder
// implementation, different code generation), so this port runs the identical
// scenario TWICE from scratch and requires both runs to produce the same
// sleep step and the same hash (internal determinism). The hash is printed so
// it can be tracked across Rust builds/platforms. The C worker-count loop
// (1..6 workers must agree) collapses to the serial port's single
// configuration.

use makepad_box3d::body::*;
use makepad_box3d::core::{hash, HASH_INIT};
use makepad_box3d::ensure;
use makepad_box3d::id::{BodyId, JointId, NULL_BODY_ID, NULL_JOINT_ID};
use makepad_box3d::joint::*;
use makepad_box3d::math_functions::{
    normalize_quat, offset_pos, quat, vec3, Pos, Transform, Vec2, Vec3, WorldTransform,
    DEG_TO_RAD,
};
use makepad_box3d::mesh::{create_grid_mesh, create_torus_mesh};
use makepad_box3d::physics_world::*;
use makepad_box3d::shape::{create_capsule_shape, create_mesh_shape};
use makepad_box3d::types::*;

// ---------------------------------------------------------------------------
// human.c scaffolding (CreateHuman only — the parts the scenario uses)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum BoneJointType {
    None,
    Revolute,
    Spherical,
}

const BONE_PELVIS: usize = 0;
const BONE_SPINE_01: usize = 1;
const BONE_SPINE_02: usize = 2;
const BONE_SPINE_03: usize = 3;
const BONE_NECK: usize = 4;
const BONE_HEAD: usize = 5;
const BONE_THIGH_L: usize = 6;
const BONE_CALF_L: usize = 7;
const BONE_THIGH_R: usize = 8;
const BONE_CALF_R: usize = 9;
const BONE_UPPER_ARM_L: usize = 10;
const BONE_LOWER_ARM_L: usize = 11;
const BONE_UPPER_ARM_R: usize = 12;
const BONE_LOWER_ARM_R: usize = 13;
const BONE_COUNT: usize = 14;

struct Bone {
    body_id: BodyId,
    joint_id: JointId,
    local_frame_a: Transform,
    local_frame_b: Transform,
    reference_frame: Transform,
    joint_type: BoneJointType,
    swing_limit: f32,
    twist_limit: Vec2,
    joint_friction: f32,
    parent_index: i32,
}

impl Default for Bone {
    fn default() -> Self {
        Bone {
            body_id: NULL_BODY_ID,
            joint_id: NULL_JOINT_ID,
            local_frame_a: Transform::IDENTITY,
            local_frame_b: Transform::IDENTITY,
            reference_frame: Transform::IDENTITY,
            joint_type: BoneJointType::None,
            swing_limit: 0.0,
            twist_limit: Vec2 { x: 0.0, y: 0.0 },
            joint_friction: 1.0,
            parent_index: -1,
        }
    }
}

#[derive(Default)]
struct Human {
    bones: Vec<Bone>,
    filter_joints: Vec<JointId>,
}

fn transform(px: f32, py: f32, pz: f32, qx: f32, qy: f32, qz: f32, qs: f32) -> Transform {
    Transform { p: vec3(px, py, pz), q: quat(vec3(qx, qy, qz), qs) }
}

// Port of CreateHuman (human.c). colorize is always false in the determinism
// scenario so the color plumbing is dropped; userData is unused (0).
fn create_human(
    world: &mut World,
    position: Pos,
    friction_torque: f32,
    hertz: f32,
    damping_ratio: f32,
    group_index: i32,
) -> Human {
    let mut human = Human::default();
    for _ in 0..BONE_COUNT {
        human.bones.push(Bone::default());
    }

    let mut body_def = default_body_def();
    body_def.body_type = BodyType::Dynamic;

    let mut shape_def = default_shape_def();
    shape_def.base_material.rolling_resistance = 0.2;

    {
        let bone = &mut human.bones[BONE_PELVIS];
        bone.parent_index = -1;

        body_def.name = "pelvis".to_string();
        bone.reference_frame = transform(0.0, 0.932087, -0.051708, 0.739169, 0.0, 0.0, 0.673520);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        let capsule = Capsule { center1: vec3(0.07, 0.0, -0.08), center2: vec3(-0.07, 0.0, -0.08), radius: 0.13 };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_PELVIS].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_SPINE_01];
        bone.parent_index = BONE_PELVIS as i32;

        body_def.name = "spine_01".to_string();
        bone.reference_frame = transform(0.0, 1.113505, -0.03481, 0.739973, 0.0, 0.0, 0.672637);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(0.000000, 0.000000, -0.182204, -0.999999, 0.000000, -0.000000, 0.001194);
        bone.local_frame_b = transform(0.000000, 0.000000, -0.007736, -1.000000, 0.000000, -0.000000, 0.000000);
        bone.swing_limit = 25.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -15.0 * DEG_TO_RAD, y: 15.0 * DEG_TO_RAD };

        let capsule = Capsule { center1: vec3(0.06, -0.0, -0.052264), center2: vec3(-0.06, 0.0, -0.052264), radius: 0.12 };
        shape_def.filter.group_index = -group_index;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_SPINE_01].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_SPINE_02];
        bone.parent_index = BONE_SPINE_01 as i32;

        // C: bodyDef.name assignment is commented out; the previous name sticks.
        bone.reference_frame = transform(0.0, 1.194336, -0.027087, 0.703611, 0.0, 0.0, 0.710586);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(0.000000, -0.000000, -0.088935, -0.998619, -0.000000, 0.000000, -0.052540);
        bone.local_frame_b = transform(-0.000000, 0.000000, -0.008199, -1.000000, 0.000000, -0.000000, 0.000000);
        bone.swing_limit = 25.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -15.0 * DEG_TO_RAD, y: 15.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.08, -0.015133, -0.091801),
            center2: vec3(-0.08, -0.015133, -0.091801),
            radius: 0.10,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_SPINE_02].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_SPINE_03];
        bone.parent_index = BONE_SPINE_02 as i32;

        body_def.name = "spine_03".to_string();
        bone.reference_frame = transform(-0.0, 1.31043, -0.028232, 0.669856, 0.000001, -0.000001, 0.742491);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(-0.000000, 0.000000, -0.124298, -0.998921, 0.000001, -0.000001, -0.046434);
        bone.local_frame_b = transform(0.000000, 0.000000, 0.000000, -1.000000, 0.000000, -0.000001, 0.000000);
        bone.swing_limit = 15.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -10.0 * DEG_TO_RAD, y: 10.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.11, -0.039753, -0.13),
            center2: vec3(-0.11, -0.039753, -0.13),
            radius: 0.145,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_SPINE_03].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_NECK];
        bone.parent_index = BONE_SPINE_03 as i32;

        body_def.name = "neck".to_string();
        bone.reference_frame = transform(0.0, 1.575582, -0.055837, 0.879922, 0.0, 0.0, 0.475118);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(0.000001, -0.000259, -0.266585, -0.942192, -0.000001, 0.000000, 0.335074);
        bone.local_frame_b = transform(0.000000, 0.000000, 0.000000, -1.000000, 0.000000, -0.000001, 0.000000);
        bone.swing_limit = 45.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -15.0 * DEG_TO_RAD, y: 15.0 * DEG_TO_RAD };
        bone.joint_friction = 0.8;

        let capsule = Capsule {
            center1: vec3(-0.000001, -0.0, -0.02),
            center2: vec3(0.0, -0.005, -0.08),
            radius: 0.07,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_NECK].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_HEAD];
        bone.parent_index = BONE_NECK as i32;

        body_def.name = "head".to_string();
        bone.reference_frame = transform(0.0, 1.653348, -0.003241, 0.750288, 0.0, 0.0, 0.661111);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(0.000000, 0.001321, -0.093873, -0.974301, -0.000000, -0.000000, -0.225251);
        bone.local_frame_b = transform(0.000000, 0.001268, -0.005104, -1.000000, 0.000000, -0.00000, 0.000000);
        bone.swing_limit = 15.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -15.0 * DEG_TO_RAD, y: 15.0 * DEG_TO_RAD };
        bone.joint_friction = 0.4;

        let capsule = Capsule {
            center1: vec3(-0.000001, 0.016892, -0.05869),
            center2: vec3(0.0, -0.003629, -0.115072),
            radius: 0.0975,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_HEAD].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_THIGH_L];
        bone.parent_index = BONE_PELVIS as i32;

        body_def.name = "thigh_l".to_string();
        bone.reference_frame = transform(0.090416, 0.986104, -0.035090, -0.703287, -0.070715, 0.053866, 0.705327);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(0.05, 0.011537, -0.055325, -0.714896, -0.022305, -0.698361, -0.026790);
        bone.local_frame_b = transform(0.0, 0.0, 0.0, -0.002064, 0.758987, 0.017046, 0.650880);
        bone.swing_limit = 10.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -60.0 * DEG_TO_RAD, y: 40.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.023719, 0.006008, -0.039068),
            center2: vec3(-0.064492, -0.004664, -0.424718),
            radius: 0.09,
        };
        shape_def.filter.group_index = -group_index;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_THIGH_L].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_CALF_L];
        bone.parent_index = BONE_THIGH_L as i32;

        body_def.name = "calf_l".to_string();
        bone.reference_frame = transform(0.101198, 0.527027, -0.037374, -0.653328, -0.066860, 0.058582, 0.751838);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Revolute;
        bone.local_frame_a = transform(-0.069989, 0.000253, -0.453844, -0.000677, 0.760087, 0.105674, 0.641171);
        bone.local_frame_b = transform(0.0, 0.0, 0.0, -0.044589, 0.765540, 0.053368, 0.639619);
        bone.twist_limit = Vec2 { x: -5.0 * DEG_TO_RAD, y: 45.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.001778, 0.0, 0.009841),
            center2: vec3(-0.078577, 0.014707, -0.41816),
            radius: 0.075,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_CALF_L].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_THIGH_R];
        bone.parent_index = BONE_PELVIS as i32;

        body_def.name = "thigh_r".to_string();
        bone.reference_frame = transform(-0.090416, 0.986104, -0.03509, -0.703287, 0.070715, -0.053865, 0.705326);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(-0.05, 0.011537, -0.055326, -0.039089, -0.714094, 0.043177, 0.697623);
        bone.local_frame_b = transform(0.0, 0.0, 0.0, 0.758805, -0.019886, -0.651012, -0.001759);
        bone.swing_limit = 10.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -30.0 * DEG_TO_RAD, y: 60.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(-0.023719, 0.006008, -0.039068),
            center2: vec3(0.064492, -0.004664, -0.424718),
            radius: 0.09,
        };
        shape_def.filter.group_index = -group_index;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_THIGH_R].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_CALF_R];
        bone.parent_index = BONE_THIGH_R as i32;

        body_def.name = "calf_r".to_string();
        bone.reference_frame = transform(-0.101198, 0.527027, -0.037373, -0.653327, 0.06686, -0.058582, 0.751839);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Revolute;
        bone.local_frame_a = transform(0.069988, 0.000253, -0.453844, 0.760086, -0.000675, -0.641171, -0.105676);
        bone.local_frame_b = transform(0.0, 0.0, 0.0, 0.765540, -0.044589, -0.639619, -0.053368);
        bone.twist_limit = Vec2 { x: -45.0 * DEG_TO_RAD, y: 5.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(-0.001820, 0.0, 0.010071),
            center2: vec3(0.077883, 0.014825, -0.418047),
            radius: 0.075,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_CALF_R].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_UPPER_ARM_L];
        bone.parent_index = BONE_SPINE_03 as i32;

        body_def.name = "upper_arm_l".to_string();
        bone.reference_frame = transform(0.20378, 1.484275, -0.115897, 0.143082, 0.695980, -0.690130, 0.13733);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(0.203780, -0.069369, -0.181921, -0.278486, 0.445600, -0.097014, 0.845266);
        bone.local_frame_b = transform(0.000000, 0.000000, 0.000000, -0.201396, -0.001586, 0.901850, 0.382234);
        bone.swing_limit = 60.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -5.0 * DEG_TO_RAD, y: 5.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.0, 0.0, 0.0),
            center2: vec3(-0.091118, 0.037775, 0.229719),
            radius: 0.075,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_UPPER_ARM_L].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_LOWER_ARM_L];
        bone.parent_index = BONE_UPPER_ARM_L as i32;

        body_def.name = "lower_arm_l".to_string();
        bone.reference_frame = transform(0.305614, 1.242908, -0.117599, 0.165048, 0.563437, -0.802002, 0.109959);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Revolute;
        bone.local_frame_a = transform(-0.095482, 0.039584, 0.240723, 0.512487, -0.180629, 0.839474, 0.003742);
        bone.local_frame_b = transform(0.0, 0.0, 0.0, 0.503803, -0.029831, 0.858168, 0.094017);
        bone.twist_limit = Vec2 { x: -5.0 * DEG_TO_RAD, y: 60.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.0, 0.0, 0.0),
            center2: vec3(-0.142406, 0.039392, 0.261092),
            radius: 0.05,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_LOWER_ARM_L].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_UPPER_ARM_R];
        bone.parent_index = BONE_SPINE_03 as i32;

        body_def.name = "upper_arm_r".to_string();
        bone.reference_frame = transform(-0.20378, 1.484276, -0.115899, 0.143083, -0.695978, 0.690132, 0.137329);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Spherical;
        bone.local_frame_a = transform(-0.203779, -0.069371, -0.181922, -0.253621, -0.414842, 0.106962, 0.867261);
        bone.local_frame_b = transform(0.000000, 0.000000, 0.000000, -0.201397, 0.001587, -0.901850, 0.382233);
        bone.swing_limit = 60.0 * DEG_TO_RAD;
        bone.twist_limit = Vec2 { x: -5.0 * DEG_TO_RAD, y: 5.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.0, 0.0, 0.0),
            center2: vec3(0.091118, 0.037775, 0.229718),
            radius: 0.075,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_UPPER_ARM_R].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    {
        let bone = &mut human.bones[BONE_LOWER_ARM_R];
        bone.parent_index = BONE_UPPER_ARM_R as i32;

        body_def.name = "lower_arm_r".to_string();
        bone.reference_frame = transform(-0.305614, 1.242907, -0.117599, 0.165048, -0.563437, 0.802002, 0.109959);
        body_def.rotation = bone.reference_frame.q;
        body_def.position = offset_pos(position, bone.reference_frame.p);
        bone.joint_type = BoneJointType::Revolute;
        bone.local_frame_a = transform(0.095484, 0.039585, 0.240723, -0.180627, 0.512487, -0.003744, -0.839474);
        bone.local_frame_b = transform(0.0, 0.0, 0.0, -0.029831, 0.503803, -0.094017, -0.858169);
        bone.twist_limit = Vec2 { x: -60.0 * DEG_TO_RAD, y: 5.0 * DEG_TO_RAD };

        let capsule = Capsule {
            center1: vec3(0.0, 0.0, 0.0),
            center2: vec3(0.142406, 0.039392, 0.261092),
            radius: 0.05,
        };
        shape_def.filter.group_index = 0;
        let body_id = create_body(world, &body_def);
        human.bones[BONE_LOWER_ARM_R].body_id = body_id;
        create_capsule_shape(world, body_id, &shape_def, &capsule);
    }

    // Create joints
    for i in 1..BONE_COUNT {
        let parent_index = human.bones[i].parent_index as usize;
        let body_id_a = human.bones[parent_index].body_id;
        let body_id_b = human.bones[i].body_id;

        human.bones[i].local_frame_a.q = normalize_quat(human.bones[i].local_frame_a.q);
        human.bones[i].local_frame_b.q = normalize_quat(human.bones[i].local_frame_b.q);

        let bone = &human.bones[i];
        match bone.joint_type {
            BoneJointType::Revolute => {
                let mut joint_def = default_revolute_joint_def();
                joint_def.base.body_id_a = body_id_a;
                joint_def.base.body_id_b = body_id_b;
                joint_def.base.local_frame_a = bone.local_frame_a;
                joint_def.base.local_frame_b = bone.local_frame_b;
                joint_def.enable_limit = true;
                joint_def.lower_angle = bone.twist_limit.x;
                joint_def.upper_angle = bone.twist_limit.y;
                joint_def.enable_spring = hertz > 0.0;
                joint_def.hertz = hertz;
                joint_def.damping_ratio = damping_ratio;
                joint_def.enable_motor = true;
                joint_def.max_motor_torque = bone.joint_friction * friction_torque;
                let joint_id = create_revolute_joint(world, &joint_def);
                human.bones[i].joint_id = joint_id;
            }
            BoneJointType::Spherical => {
                let mut joint_def = default_spherical_joint_def();
                joint_def.base.body_id_a = body_id_a;
                joint_def.base.body_id_b = body_id_b;
                joint_def.base.local_frame_a = bone.local_frame_a;
                joint_def.base.local_frame_b = bone.local_frame_b;
                joint_def.enable_cone_limit = true;
                joint_def.cone_angle = bone.swing_limit;
                joint_def.enable_twist_limit = true;
                joint_def.lower_twist_angle = bone.twist_limit.x;
                joint_def.upper_twist_angle = bone.twist_limit.y;
                joint_def.enable_spring = hertz > 0.0;
                joint_def.hertz = hertz;
                joint_def.damping_ratio = damping_ratio;
                joint_def.enable_motor = true;
                joint_def.max_motor_torque = bone.joint_friction * friction_torque;
                let joint_id = create_spherical_joint(world, &joint_def);
                human.bones[i].joint_id = joint_id;
            }
            BoneJointType::None => {}
        }
    }

    // Disable some collisions
    let mut filter_def = default_filter_joint_def();
    filter_def.base.body_id_a = human.bones[BONE_THIGH_L].body_id;
    filter_def.base.body_id_b = human.bones[BONE_THIGH_R].body_id;
    let filter_joint = create_filter_joint(world, &filter_def);
    human.filter_joints.push(filter_joint);

    human
}

// ---------------------------------------------------------------------------
// determinism.c scenario
// ---------------------------------------------------------------------------

const RAGDOLL_GROUP_SIZE: usize = 2;
const RAGDOLL_GRID_COUNT: usize = 2;
const GRID_SIZE: f32 = 15.0;

#[derive(Default)]
struct FallingRagdollData {
    groups: Vec<Vec<Human>>, // [grid*grid][group_size]
    step_count: i32,
    sleep_step: i32,
    hash: u32,
}

fn create_group(data: &mut FallingRagdollData, world: &mut World, row_index: usize, column_index: usize) {
    let group_index = row_index * RAGDOLL_GRID_COUNT + column_index;

    let span = RAGDOLL_GRID_COUNT as f32 * GRID_SIZE;
    let group_distance = 1.0 * span / RAGDOLL_GRID_COUNT as f32;

    let mut position = makepad_box3d::math_functions::pos(
        -0.5 * span + group_distance * (column_index as f32 + 0.5),
        15.0,
        -0.5 * span + group_distance * (row_index as f32 + 0.5),
    );

    let friction_torque = 5.0;
    let hertz = 1.0;
    let damping_ratio = 0.7;

    for _ in 0..RAGDOLL_GROUP_SIZE {
        let human = create_human(world, position, friction_torque, hertz, damping_ratio, group_index as i32);
        data.groups[group_index].push(human);
        position.x += 0.75;
    }
}

fn create_falling_ragdolls(world: &mut World) -> FallingRagdollData {
    let mut data = FallingRagdollData::default();
    for _ in 0..RAGDOLL_GRID_COUNT * RAGDOLL_GRID_COUNT {
        data.groups.push(Vec::new());
    }
    data.sleep_step = 0;

    let half_mesh_grid_rows = 4;
    let mesh_grid_cell_width = GRID_SIZE / (2.0 * half_mesh_grid_rows as f32);
    let grid_mesh = create_grid_mesh(2 * half_mesh_grid_rows, 2 * half_mesh_grid_rows, mesh_grid_cell_width, 0, true);
    let torus_mesh = create_torus_mesh(16, 16, 0.25 * GRID_SIZE, 1.0);

    let span = GRID_SIZE * RAGDOLL_GRID_COUNT as f32;
    let mut body_def = default_body_def();
    let shape_def = default_shape_def();

    // C mutates position.x/.z in place; track f32 locals and assign through pos()
    // so the float expressions stay identical in both precision modes.
    let mut px = -0.5 * span + 0.5 * GRID_SIZE;
    for i in 0..RAGDOLL_GRID_COUNT {
        let mut pz = -0.5 * span + 0.5 * GRID_SIZE;
        for j in 0..RAGDOLL_GRID_COUNT {
            body_def.position = makepad_box3d::math_functions::pos(px, 0.0, pz);
            let body = create_body(world, &body_def);
            create_mesh_shape(world, body, &shape_def, &grid_mesh, Vec3::ONE);
            create_mesh_shape(world, body, &shape_def, &torus_mesh, Vec3::ONE);

            create_group(&mut data, world, i, j);

            pz += GRID_SIZE;
        }

        px += GRID_SIZE;
    }

    data
}

#[cfg(not(feature = "double-precision"))]
fn hash_world_transform(h: u32, xf: &WorldTransform) -> u32 {
    // C hashes the raw 28 bytes of b3WorldTransform (float mode): p then q.
    let mut bytes = [0u8; 28];
    bytes[0..4].copy_from_slice(&xf.p.x.to_le_bytes());
    bytes[4..8].copy_from_slice(&xf.p.y.to_le_bytes());
    bytes[8..12].copy_from_slice(&xf.p.z.to_le_bytes());
    bytes[12..16].copy_from_slice(&xf.q.v.x.to_le_bytes());
    bytes[16..20].copy_from_slice(&xf.q.v.y.to_le_bytes());
    bytes[20..24].copy_from_slice(&xf.q.v.z.to_le_bytes());
    bytes[24..28].copy_from_slice(&xf.q.s.to_le_bytes());
    hash(h, &bytes)
}

#[cfg(feature = "double-precision")]
fn hash_world_transform(h: u32, xf: &WorldTransform) -> u32 {
    // Double precision: the position is three f64 (C hashes the raw 40-byte struct).
    let mut bytes = [0u8; 40];
    bytes[0..8].copy_from_slice(&xf.p.x.to_le_bytes());
    bytes[8..16].copy_from_slice(&xf.p.y.to_le_bytes());
    bytes[16..24].copy_from_slice(&xf.p.z.to_le_bytes());
    bytes[24..28].copy_from_slice(&xf.q.v.x.to_le_bytes());
    bytes[28..32].copy_from_slice(&xf.q.v.y.to_le_bytes());
    bytes[32..36].copy_from_slice(&xf.q.v.z.to_le_bytes());
    bytes[36..40].copy_from_slice(&xf.q.s.to_le_bytes());
    hash(h, &bytes)
}

fn update_falling_ragdolls(world: &World, data: &mut FallingRagdollData) -> bool {
    if data.hash == 0 {
        let move_count = world_get_body_events(world).move_events.len();

        if move_count == 0 {
            let awake_count = world_get_awake_body_count(world);
            assert!(awake_count == 0, "no move events but {} awake bodies", awake_count);

            data.hash = HASH_INIT;
            for i in 0..RAGDOLL_GRID_COUNT {
                for j in 0..RAGDOLL_GRID_COUNT {
                    for k in 0..RAGDOLL_GROUP_SIZE {
                        let group_index = i * RAGDOLL_GRID_COUNT + j;
                        let human = &data.groups[group_index][k];

                        for b in 0..BONE_COUNT {
                            let body_id = human.bones[b].body_id;
                            let xf = body_get_transform(world, body_id);
                            data.hash = hash_world_transform(data.hash, &xf);
                        }
                    }
                }
            }

            data.sleep_step = data.step_count;
        }
    }

    data.step_count += 1;

    data.hash != 0
}

fn run_scenario() -> (i32, u32) {
    run_scenario_with_workers(1)
}

fn run_scenario_with_workers(worker_count: u32) -> (i32, u32) {
    let mut world_def = default_world_def();
    world_def.worker_count = worker_count;
    run_scenario_with_def(world_def)
}

fn run_scenario_with_def(world_def: makepad_box3d::types::WorldDef) -> (i32, u32) {
    let mut world = create_world(&world_def);

    let mut data = create_falling_ragdolls(&mut world);

    let time_step = 1.0 / 60.0;

    let step_limit = 1000;
    let mut done = false;
    for _ in 0..step_limit {
        let sub_step_count = 4;
        world_step(&mut world, time_step, sub_step_count);

        done = update_falling_ragdolls(&world, &mut data);
        if done {
            break;
        }
    }

    destroy_world(world);

    assert!(done, "ragdolls did not settle within {} steps", step_limit);
    (data.sleep_step, data.hash)
}

// C: test_determinism.c runs the scenario with 1..N workers and requires the
// same sleep step and hash for every worker count (thread-count determinism).
#[test]
fn determinism_across_worker_counts() {
    // Independent simultaneous impacts over several ticks. Compare the
    // published order directly, without sorting or folding it into the pose hash.
    let hit_sequence = |workers| {
        use makepad_box3d::shape::create_box_set_shape;
        use makepad_box3d::{create_box_set, pos, SetBox, AABB};
        let mut w = create_world(&WorldDef { worker_count: workers, gravity: Vec3::ZERO, ..default_world_def() });
        let fixed = create_body(&mut w, &default_body_def());
        let def = ShapeDef { enable_hit_events: true, ..default_shape_def() };
        let box_at = |x, y| SetBox {
            bounds: AABB { lower_bound: vec3(x - 0.2, y, -0.2), upper_bound: vec3(x + 0.2, y + 0.2, 0.2) },
            material: 0, user_data: 0,
        };
        let tiles: Vec<_> = (0..48).map(|x| box_at(x as f32, -0.2)).collect();
        create_box_set_shape(&mut w, fixed, &def, &create_box_set(&tiles));
        let striker = create_box_set(&[box_at(0.0, 0.2), box_at(0.0, 0.0)]);
        for x in 0..tiles.len() {
            let body = create_body(&mut w, &BodyDef {
                body_type: BodyType::Dynamic, position: pos(x as f32, if x % 2 == 0 { 0.0 } else { 0.1 }, 0.0),
                linear_velocity: vec3(0.0, -3.0, 0.0), ..default_body_def()
            });
            create_box_set_shape(&mut w, body, &def, &striker);
        }
        let mut sequence = Vec::new();
        let mut hit_ticks = 0;
        for tick in 0..5 {
            world_step(&mut w, 1.0 / 60.0, 4);
            hit_ticks += usize::from(!w.contact_hit_events.is_empty());
            for h in &w.contact_hit_events {
                sequence.push((
                    tick, (h.contact_id.index1, h.contact_id.generation),
                    (h.shape_id_a.index1, h.shape_id_a.generation, h.child_index_a),
                    (h.shape_id_b.index1, h.shape_id_b.generation, h.child_index_b),
                    [h.point.x.to_bits(), h.point.y.to_bits(), h.point.z.to_bits()],
                    [h.normal.x.to_bits(), h.normal.y.to_bits(), h.normal.z.to_bits()], h.approach_speed.to_bits(),
                    (h.user_material_id_a, h.user_material_id_b),
                ));
            }
        }
        assert!(hit_ticks >= 2 && sequence.len() >= tiles.len(), "both batches of set impacts must contribute to the sequence");
        destroy_world(w);
        sequence
    };
    let hits = hit_sequence(1);
    let (sleep_step1, hash1) = run_scenario_with_workers(1);
    println!("workers=1: sleepStep={} hash=0x{:08X}", sleep_step1, hash1);

    for worker_count in [2u32, 4u32] {
        let (sleep_step, hash) = run_scenario_with_workers(worker_count);
        println!("workers={}: sleepStep={} hash=0x{:08X}", worker_count, sleep_step, hash);
        assert_eq!(hit_sequence(worker_count), hits, "hit-event order, winning children and payload at {worker_count} workers");
        ensure!(sleep_step == sleep_step1);
        ensure!(hash == hash1);
    }

    ensure!(hash1 != 0);
}

// PORT EXTENSION — not in upstream C. The adaptive broad-phase hybrid
// (WorldDef.enable_broad_phase_hybrid) re-baselines the hash (a refitted tree
// reports a mover's pairs in another order, so contact creation order changes),
// but must still be fully deterministic: pairs are found per mover on the same
// tree at every worker count. This asserts the ON-path hash is identical
// across worker counts.
#[test]
fn determinism_broad_phase_hybrid_across_worker_counts() {
    let mut def1 = default_world_def();
    def1.worker_count = 1;
    def1.enable_broad_phase_hybrid = true;
    let (sleep_step1, hash1) = run_scenario_with_def(def1);
    println!("hybrid workers=1: sleepStep={} hash=0x{:08X}", sleep_step1, hash1);

    for worker_count in [2u32, 4u32] {
        let mut def = default_world_def();
        def.worker_count = worker_count;
        def.enable_broad_phase_hybrid = true;
        let (sleep_step, hash) = run_scenario_with_def(def);
        println!("hybrid workers={}: sleepStep={} hash=0x{:08X}", worker_count, sleep_step, hash);
        ensure!(sleep_step == sleep_step1);
        ensure!(hash == hash1);
    }

    ensure!(hash1 != 0);
}

// The external task-system hooks (C: b3WorldDef enqueueTask/finishTask) must
// also be bit-deterministic: the same tasks run, just on user threads.
#[test]
fn determinism_with_external_task_system() {
    let (sleep_step1, hash1) = run_scenario_with_workers(1);

    let mut world_def = default_world_def();
    world_def.worker_count = 4;
    world_def.enqueue_task = Some(makepad_box3d::test_utils::thread_per_task_enqueue);
    world_def.finish_task = Some(makepad_box3d::test_utils::thread_per_task_finish);
    let (sleep_step, hash) = run_scenario_with_def(world_def);
    println!("external tasks: sleepStep={} hash=0x{:08X}", sleep_step, hash);

    ensure!(sleep_step == sleep_step1);
    ensure!(hash == hash1);
    ensure!(hash1 != 0);
}

#[test]
fn determinism_test() {
    let (sleep_step1, hash1) = run_scenario();
    println!("run 1: sleepStep={} hash=0x{:08X}", sleep_step1, hash1);

    let (sleep_step2, hash2) = run_scenario();
    println!("run 2: sleepStep={} hash=0x{:08X}", sleep_step2, hash2);

    ensure!(sleep_step1 == sleep_step2);
    ensure!(hash1 == hash2);
    ensure!(hash1 != 0);
}

// ---------------------------------------------------------------------------
// PORT EXTENSION — not in upstream C: box set contacts on the 4-wide solver,
// the refit-only broad-phase hybrid and several island splits a step.
// ---------------------------------------------------------------------------

use makepad_box3d::contact::{SIM_SET_CONTACT, SIM_WIDE_SOLVER};
use makepad_box3d::hull::make_box_hull;
use makepad_box3d::math_functions::{make_quat_from_axis_angle, pos, Quat};
use makepad_box3d::shape::{create_box_set_shape, create_hull_shape, shape_get_contact_data};
use makepad_box3d::{create_box_set, SetBox, AABB};

fn set_box(lower: Vec3, upper: Vec3, material: u32) -> SetBox {
    SetBox { bounds: AABB { lower_bound: lower, upper_bound: upper }, material, user_data: 0 }
}

/// Every body's pose and velocity, bit for bit.
fn body_state_bits(world: &World, bodies: &[BodyId], out: &mut Vec<u32>) {
    for &body in bodies {
        let xf = body_get_transform(world, body);
        let (v, w) = (body_get_linear_velocity(world, body), body_get_angular_velocity(world, body));
        out.extend([xf.p.x as f32, xf.p.y as f32, xf.p.z as f32].map(f32::to_bits));
        out.extend([xf.q.v.x, xf.q.v.y, xf.q.v.z, xf.q.s, v.x, v.y, v.z, w.x, w.y, w.z].map(f32::to_bits));
    }
}

const BODIES: usize = 24;

struct RockingRun {
    /// Body zero's manifold count at each change, zeros dropped.
    phases: Vec<usize>,
    /// Ticks on which some contact sat in the 4-wide array.
    wide_ticks: usize,
    /// Per tick and body: position, velocity, normal load and friction impulse.
    samples: Vec<[f32; 11]>,
    /// Body state bits and the graph's contact arrays, per tick.
    bits: Vec<u32>,
}

/// Bodies on two box set feet with their own materials. Tilted by `tilt` radians, each
/// lands on one foot (one manifold: the right foot for a negative tilt), settles on both
/// (two), then on tick 90 is tipped onto its left foot (one) and settles again. `wide`
/// off keeps every set contact on the scalar solver.
fn run_rocking_feet(workers: u32, wide: bool, tilt: f32, ticks: usize) -> RockingRun {
    let mut world = create_world(&WorldDef { worker_count: workers, ..default_world_def() });
    world.enable_wide_set_contacts = wide;
    let ground = create_body(&mut world, &BodyDef { position: pos(0.0, -0.5, 0.0), ..default_body_def() });
    create_hull_shape(&mut world, ground, &default_shape_def(), &make_box_hull(100.0, 0.5, 10.0));

    let left = SurfaceMaterial { friction: 0.2, restitution: 0.0, ..default_surface_material() };
    let right = SurfaceMaterial { friction: 0.8, restitution: 0.4, ..default_surface_material() };
    let feet = create_box_set(&[
        set_box(vec3(-1.0, 0.0, -0.5), vec3(-0.5, 0.5, 0.5), 0),
        set_box(vec3(0.5, 0.0, -0.5), vec3(1.0, 0.5, 0.5), 1),
    ]);
    let def = ShapeDef { density: 2.0, base_material: left, materials: vec![left, right], ..default_shape_def() };
    let mut bodies = Vec::new();
    let mut shapes = Vec::new();
    for i in 0..BODIES {
        let body = create_body(&mut world, &BodyDef {
            body_type: BodyType::Dynamic,
            position: pos(4.0 * i as f32 - 2.0 * BODIES as f32, 0.9, 0.0),
            rotation: make_quat_from_axis_angle(vec3(0.0, 0.0, 1.0), tilt),
            linear_velocity: vec3(0.5, 0.0, 0.0),
            enable_sleep: false,
            ..default_body_def()
        });
        shapes.push(create_box_set_shape(&mut world, body, &def, &feet));
        bodies.push(body);
    }

    let mut run = RockingRun { phases: Vec::new(), wide_ticks: 0, samples: Vec::new(), bits: Vec::new() };
    for tick in 0..ticks {
        if tick == 90 {
            for &body in &bodies {
                body_set_angular_velocity(&mut world, body, vec3(0.0, 0.0, 2.5));
            }
        }
        world_step(&mut world, 1.0 / 60.0, 4);

        let mut any_wide = false;
        for (i, &shape) in shapes.iter().enumerate() {
            let data = shape_get_contact_data(&world, shape, 1);
            let (mut load, mut friction, mut count) = (0.0f32, 0.0f32, 0);
            if let Some(c) = data.first() {
                count = c.manifolds.len();
                let flags = world.contacts[(c.contact_id.index1 - 1) as usize].flags;
                assert!(flags & SIM_SET_CONTACT != 0);
                let is_wide = flags & SIM_WIDE_SOLVER != 0;
                assert_eq!(is_wide, wide && count == 1, "tick {tick} body {i}: {count} manifolds, 4-wide {is_wide}");
                any_wide |= is_wide;
                for m in c.manifolds {
                    load += m.points[..m.point_count as usize].iter().map(|p| p.total_normal_impulse).sum::<f32>();
                    friction += (m.friction_impulse.x * m.friction_impulse.x
                        + m.friction_impulse.y * m.friction_impulse.y
                        + m.friction_impulse.z * m.friction_impulse.z).sqrt();
                }
            }
            if i == 0 && count > 0 && run.phases.last() != Some(&count) {
                run.phases.push(count);
            }
            let p = body_get_position(&world, bodies[i]);
            let (v, w) = (body_get_linear_velocity(&world, bodies[i]), body_get_angular_velocity(&world, bodies[i]));
            // Positions relative to the start column, so every body compares at the same scale.
            let x = p.x as f32 - (4.0 * i as f32 - 2.0 * BODIES as f32);
            run.samples.push([x, p.y as f32, p.z as f32, v.x, v.y, v.z, w.x, w.y, w.z, load, friction]);
        }
        run.wide_ticks += usize::from(any_wide);

        body_state_bits(&world, &bodies, &mut run.bits);
        for color in &world.constraint_graph.colors {
            run.bits.push(color.convex_contacts.len() as u32);
            run.bits.extend(color.convex_contacts.iter().map(|&id| id as u32));
            run.bits.push(color.contacts.len() as u32);
            run.bits.extend(color.contacts.iter().flat_map(|spec| [spec.contact_id as u32, spec.manifold_count as u32]));
        }
    }
    destroy_world(world);
    run
}

#[test]
fn test_set_contact_wide_simd_matches_scalar_and_promotes_demotes() {
    let wide = run_rocking_feet(1, true, -0.35, 150);
    assert_eq!(wide.phases, [1, 2, 1, 2], "a body must land on one foot, settle on two, tip onto one and settle again");
    assert!(wide.wide_ticks > 0, "single-manifold set contacts must reach the 4-wide solver");

    // The scalar solver is the reference: same manifolds, same per-patch materials. The
    // two differ by rounding only, which a body tipping over one foot's edge amplifies
    // about fivefold a tick, so compare each foot's landing: the impact step and the one
    // after carry that patch's friction and restitution.
    for tilt in [-0.35, 0.35] {
        let ticks = 26;
        let wide = run_rocking_feet(1, true, tilt, ticks);
        let scalar = run_rocking_feet(1, false, tilt, ticks);
        assert!(wide.wide_ticks > 0 && scalar.wide_ticks == 0, "tilt {tilt}: only the reference stays scalar");
        assert_eq!(scalar.phases, [1], "tilt {tilt}: the reference must land on one foot");
        assert_eq!(wide.phases, [1], "tilt {tilt}: the bodies must land on one foot");
        let landing = wide.samples.iter().position(|sample| sample[9] > 0.0).expect("the bodies must land") / BODIES;
        let compared = (landing + 2) * BODIES;
        assert!(compared <= wide.samples.len(), "tilt {tilt}: the landing must be inside the run");
        let mut worst = (0.0f32, 0, 0);
        for (n, (a, b)) in wide.samples[..compared].iter().zip(&scalar.samples).enumerate() {
            for k in 0..a.len() {
                let diff = (a[k] - b[k]).abs();
                if diff > worst.0 {
                    worst = (diff, n, k);
                }
            }
        }
        println!("tilt {tilt}: 4-wide vs scalar worst difference {} at sample {} field {}", worst.0, worst.1, worst.2);
        assert!(worst.0 < 1e-5, "tilt {tilt}: 4-wide and scalar set contacts differ by {} (sample {}, field {})",
            worst.0, worst.1, worst.2);
    }
    // The two feet bounce and grip differently, so a solver that ignored the patch would show.
    let (right, left) = (run_rocking_feet(1, true, -0.35, 26), run_rocking_feet(1, true, 0.35, 26));
    let (bounce_right, bounce_left) = (right.samples.last().unwrap()[4], left.samples.last().unwrap()[4]);
    assert!((bounce_right - bounce_left).abs() > 0.1, "the feet's restitutions must act: {bounce_right} against {bounce_left}");

    for workers in [2, 4] {
        let other = run_rocking_feet(workers, true, -0.35, 150);
        assert!(other.bits == wide.bits, "{workers} workers changed the body states or the graph's contact order");
    }
}

/// 200 two-box bodies thrown at each other over a slab. Returns per tick the body state
/// bits and the contacts in id order, and the first tick's shape pairs sorted.
fn run_moving_sets(workers: u32, hybrid: bool, ticks: usize) -> (Vec<u32>, Vec<(i32, i32, i32)>) {
    let mut world = create_world(&WorldDef { worker_count: workers, enable_broad_phase_hybrid: hybrid, ..default_world_def() });
    let ground = create_body(&mut world, &default_body_def());
    create_box_set_shape(&mut world, ground, &default_shape_def(), &create_box_set(&[
        set_box(vec3(-30.0, -1.0, -30.0), vec3(30.0, 0.0, 30.0), 0),
    ]));
    let piece = create_box_set(&[
        set_box(vec3(-0.4, -0.2, -0.2), vec3(0.0, 0.2, 0.2), 0),
        set_box(vec3(0.0, -0.2, -0.2), vec3(0.4, 0.6, 0.2), 0),
    ]);
    let mut bodies = Vec::new();
    for i in 0..200 {
        let (x, z) = ((i % 20) as f32 - 9.5, (i / 20) as f32 - 4.5);
        let body = create_body(&mut world, &BodyDef {
            body_type: BodyType::Dynamic,
            position: pos(x, 0.25 + 0.5 * ((i * 7) % 5) as f32, z),
            linear_velocity: vec3(-0.6 * x, 0.0, -0.6 * z),
            angular_velocity: vec3(0.0, 0.3 * ((i % 3) as f32 - 1.0), 1.0),
            ..default_body_def()
        });
        create_box_set_shape(&mut world, body, &default_shape_def(), &piece);
        bodies.push(body);
    }
    let mut bits = Vec::new();
    let mut first_pairs = Vec::new();
    for tick in 0..ticks {
        world_step(&mut world, 1.0 / 60.0, 4);
        body_state_bits(&world, &bodies, &mut bits);
        let before = bits.len();
        for c in world.contacts.iter().filter(|c| c.set_index != makepad_box3d::core::NULL_INDEX) {
            bits.extend([c.contact_id as u32, c.shape_id_a as u32, c.shape_id_b as u32, c.manifold_count() as u32]);
            if tick == 0 {
                first_pairs.push((c.shape_id_a, c.shape_id_b, c.child_index));
            }
        }
        assert!(bits.len() > before, "tick {tick} must hold contacts");
    }
    destroy_world(world);
    first_pairs.sort_unstable();
    (bits, first_pairs)
}

#[test]
fn test_hybrid_broadphase_parallel_determinism() {
    let ticks = 40;
    let (bits1, pairs1) = run_moving_sets(1, true, ticks);
    for workers in [2, 4] {
        let (bits, pairs) = run_moving_sets(workers, true, ticks);
        assert!(pairs == pairs1, "{workers} workers found another pair set");
        assert!(bits == bits1, "{workers} workers changed the contact order or the body states");
    }
    // Refit or rebuild, the tree holds the same proxies: the first step finds the same pairs.
    let (_, exact_pairs) = run_moving_sets(1, false, 1);
    assert!(pairs1 == exact_pairs, "the hybrid's first step must find the exact broad phase's pair set");
}

/// 16 two-cube stacks. On tick 10 every top cube is set down beside its stack, so 16
/// islands lose their only contact at once. Returns the awake island count after each of
/// the next three steps, the step the world fell asleep on, and the final state bits.
fn run_detaching_stacks(workers: u32) -> (Vec<usize>, usize, Vec<u32>) {
    let mut world = create_world(&WorldDef { worker_count: workers, ..default_world_def() });
    let ground = create_body(&mut world, &BodyDef { position: pos(0.0, -0.5, 0.0), ..default_body_def() });
    create_hull_shape(&mut world, ground, &default_shape_def(), &make_box_hull(60.0, 0.5, 10.0));
    let cube = make_box_hull(0.25, 0.25, 0.25);
    let column = |i: usize| 3.0 * i as f32 - 24.0;
    let mut bodies = Vec::new();
    let mut tops = Vec::new();
    for i in 0..16 {
        for level in 0..2 {
            let body = create_body(&mut world, &BodyDef {
                body_type: BodyType::Dynamic,
                position: pos(column(i), 0.25 + 0.5 * level as f32, 0.0),
                ..default_body_def()
            });
            create_hull_shape(&mut world, body, &default_shape_def(), &cube);
            bodies.push(body);
            if level == 1 {
                tops.push(body);
            }
        }
    }
    let islands = |world: &World| world.solver_sets[AWAKE_SET as usize].island_sims.len();
    for _ in 0..10 {
        world_step(&mut world, 1.0 / 60.0, 4);
    }
    assert_eq!(islands(&world), 16, "each stack must be one island before it detaches");
    for (i, &top) in tops.iter().enumerate() {
        body_set_transform(&mut world, top, pos(column(i) + 1.2, 0.25, 0.0), Quat::IDENTITY);
    }
    let mut counts = Vec::new();
    for _ in 0..3 {
        world_step(&mut world, 1.0 / 60.0, 4);
        counts.push(islands(&world));
    }
    let mut sleep_step = 0;
    while world_get_awake_body_count(&world) > 0 {
        world_step(&mut world, 1.0 / 60.0, 4);
        sleep_step += 1;
        assert!(sleep_step < 600, "the detached cubes must fall asleep");
    }
    let mut bits = Vec::new();
    body_state_bits(&world, &bodies, &mut bits);
    destroy_world(world);
    (counts, sleep_step, bits)
}

#[test]
fn test_multi_island_split_per_step() {
    let (counts, sleep_step, bits) = run_detaching_stacks(1);
    println!("islands after the detach: {counts:?}, asleep after {sleep_step} more steps");
    // The first step removes the contacts; each later step splits MAX_ISLAND_SPLITS_PER_STEP islands.
    assert_eq!(counts, [16, 24, 32], "all 16 islands must split within two steps of losing their contact");
    for workers in [2, 4] {
        assert!(run_detaching_stacks(workers) == (counts.clone(), sleep_step, bits.clone()),
            "{workers} workers changed the split order or the sleep step");
    }
}
