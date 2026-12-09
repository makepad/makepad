use makepad_widgets::*;
use crate::App;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let Row = View{width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5}}
    let Column = View{width: Fill height: Fit flow: Down spacing: 10}
    let Rule = RectView{width: Fill height: 1 draw_bg.color: #x364047}
    let Info = Label{width: Fill height: Fit draw_text +: {color: #xc5d1d4 text_style: theme.font_regular{font_size: 11.5}}}
    let Title = Label{width: Fill height: Fit draw_text +: {color: #xf0f4f0 text_style: theme.font_bold{font_size: 18}}}
    let Caption = Label{height: Fit draw_text +: {color: #x95bcb9 text_style: theme.font_bold{font_size: 10}}}
    let Action = ButtonFlat{width: Fill height: 34 padding: Inset{left: 8 right: 8} draw_text.text_style.font_size: 11}
    let PrimaryAction = ButtonFlat{
        width: Fill height: 36 padding: Inset{left: 8 right: 8}
        draw_bg +: {color: #x1d7c74 color_hover: #x25998f color_down: #x16615b}
        draw_text +: {color: #xffffff text_style: theme.font_bold{font_size: 11.5}}
    }
    let DangerAction = ButtonFlat{
        width: Fill height: 36 padding: Inset{left: 8 right: 8}
        draw_bg +: {color: #x9c2b2b color_hover: #xb83434 color_down: #x7d2020}
        draw_text +: {color: #xffffff text_style: theme.font_bold{font_size: 11}}
    }
    let JogBtn = ButtonFlat{width: Fill height: 30 padding: Inset{left: 2 right: 2} draw_text.text_style.font_size: 10.5}
    let JogRow = View{width: Fill height: Fit flow: Right spacing: 4 align: Align{y: 0.5}}
    let JogLabel = Label{width: 82 height: Fit draw_text +: {color: #xc5d1d4 text_style: theme.font_regular{font_size: 11}}}
    let Field = TextInput{width: Fill height: 36 draw_text.text_style.font_size: 11}
    let Joint = SliderFlat{
        width: Fill height: 34 min: -360 max: 360 step: 0.5 precision: 1
        draw_bg +: {handle_color: #x86c5c0 handle_color_hover: #xb3e3d9 handle_color_drag: #xc3f1dc}
    }
    let CartSlider = SliderFlat{
        width: Fill height: 34 min: -950 max: 950 step: 1.0 precision: 0
        draw_bg +: {handle_color: #x38e8d8 handle_color_hover: #x7ff5ea handle_color_drag: #xfff09e}
    }
    let RpySlider = SliderFlat{
        width: Fill height: 34 min: -180 max: 180 step: 0.5 precision: 1
        draw_bg +: {handle_color: #x86c5c0 handle_color_hover: #xb3e3d9 handle_color_drag: #xc3f1dc}
    }
    let Tabs = SegmentedControlFlat{
        segment_height: 32 segment_padding: 10
        draw_bg +: {color: #x172227 border_color: #x435458 radius: 14.0}
        draw_pill +: {color: #x385452 radius: 12.0}
        draw_text +: {color: #xb8c9ca text_style: theme.font_regular{font_size: 11}}
        draw_text_selected +: {color: #xeff7ef text_style: theme.font_bold{font_size: 11}}
    }

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.title: "Robot · UFACTORY 850"
                window.inner_size: vec2(1170, 766)
                body +: {
                    flow: Down
                    RectView{
                        width: Fill height: 58 flow: Right align: Align{y: 0.5} spacing: 14
                        padding: Inset{left: 22 right: 18} draw_bg.color: #x1b2529
                        Label{text: "Robot" draw_text +: {color: #xf5f5e9 text_style: theme.font_bold{font_size: 21}}}
                        Caption{text: "UFACTORY 850"}
                        View{width: Fill height: 1}
                        link_badge := Caption{text: "Offline preview"}
                        quick_stop := DangerAction{visible: false width: 82 height: 34 text: "STOP"}
                    }
                    Rule{}
                    View{
                        width: Fill height: Fill flow: Right
                        RectView{
                            width: Fill height: Fill flow: Down draw_bg.color: #x1a2329
                            View{
                                width: Fill height: 52 flow: Right align: Align{y: 0.5} padding: Inset{left: 18 right: 14}
                                viewport_hint := Caption{text: "Drag to orbit  ·  Scroll to zoom"}
                                View{width: Fill height: 1}
                                camera_tabs := Tabs{options: ["Studio" "Front" "Top"]}
                            }
                            scene := RobotScene{width: Fill height: Fill}
                            transport := View{visible: false width: Fill height: Fit flow: Down padding: Inset{left: 14 right: 14 top: 8} spacing: 5
                                Row{
                                    replay_button := Action{width: 88 text: "Play"}
                                    timecode := Info{text: "0:00.000"}
                                    event_steps := Row{width: Fit visible: false
                                        previous_event := Action{width: 100 text: "Previous event"}
                                        next_event := Action{width: 90 text: "Next event"}
                                    }
                                    speed := DropDown{width: 76 labels: ["0.25×" "0.5×" "1×" "2×"] selected_item: 2}
                                }
                                session_track := SessionTrack{}
                            }
                            View{width: Fill height: 50 flow: Right align: Align{y: 0.5} padding: Inset{left: 18 right: 12} spacing: 8
                                point_label := Info{text: "Flange"}
                            }
                        }
                        RectView{width: 1 height: Fill draw_bg.color: #x394349}
                        RectView{
                            width: 348 height: Fill flow: Down padding: 16 spacing: 12 draw_bg.color: #x20292e
                            tabs := Tabs{segment_padding: 6 options: ["Pose" "Draw" "Path" "Sessions" "Zones" "Controller"]}
                            Rule{}
                            ScrollYView{
                                width: Fill height: Fill flow: Down spacing: 12
                                pose_panel := Column{
                                    spacing: 7
                                    pose_title := Title{text: "Joint pose"}
                                    pose_hint := Info{text: "Drag a joint to pose the preview."}
                                    live_header := Column{
                                        visible: false spacing: 6
                                        live_motion_status := Info{text: "Disconnected"}
                                        Row{
                                            pose_enable := Action{text: "Enable"}
                                            pose_manual := Action{text: "Hand-guide"}
                                            pose_disable := Action{width: 68 text: "Off"}
                                            speed_cap := DropDown{width: 78 height: 34 labels: ["10°/s" "30°/s" "60°/s" "120°/s" "180°/s"] selected_item: 1}
                                        }
                                    }
                                    pose_mode := Tabs{options: ["Joints" "IK"]}
                                    joints_mode_panel := Column{
                                        spacing: 10
                                        live_controls := Column{
                                            visible: false spacing: 6
                                            Caption{text: "LIVE JOINT JOG"}
                                            JogRow{
                                                jog_label_1 := JogLabel{text: "J1  0.0°"}
                                                jog_1_m10 := JogBtn{text: "-10°"}
                                                jog_1_m2 := JogBtn{text: "-2°"}
                                                jog_1_p2 := JogBtn{text: "+2°"}
                                                jog_1_p10 := JogBtn{text: "+10°"}
                                            }
                                            JogRow{
                                                jog_label_2 := JogLabel{text: "J2  0.0°"}
                                                jog_2_m10 := JogBtn{text: "-10°"}
                                                jog_2_m2 := JogBtn{text: "-2°"}
                                                jog_2_p2 := JogBtn{text: "+2°"}
                                                jog_2_p10 := JogBtn{text: "+10°"}
                                            }
                                            JogRow{
                                                jog_label_3 := JogLabel{text: "J3  0.0°"}
                                                jog_3_m10 := JogBtn{text: "-10°"}
                                                jog_3_m2 := JogBtn{text: "-2°"}
                                                jog_3_p2 := JogBtn{text: "+2°"}
                                                jog_3_p10 := JogBtn{text: "+10°"}
                                            }
                                            JogRow{
                                                jog_label_4 := JogLabel{text: "J4  0.0°"}
                                                jog_4_m10 := JogBtn{text: "-10°"}
                                                jog_4_m2 := JogBtn{text: "-2°"}
                                                jog_4_p2 := JogBtn{text: "+2°"}
                                                jog_4_p10 := JogBtn{text: "+10°"}
                                            }
                                            JogRow{
                                                jog_label_5 := JogLabel{text: "J5  0.0°"}
                                                jog_5_m10 := JogBtn{text: "-10°"}
                                                jog_5_m2 := JogBtn{text: "-2°"}
                                                jog_5_p2 := JogBtn{text: "+2°"}
                                                jog_5_p10 := JogBtn{text: "+10°"}
                                            }
                                            JogRow{
                                                jog_label_6 := JogLabel{text: "J6  0.0°"}
                                                jog_6_m10 := JogBtn{text: "-10°"}
                                                jog_6_m2 := JogBtn{text: "-2°"}
                                                jog_6_p2 := JogBtn{text: "+2°"}
                                                jog_6_p10 := JogBtn{text: "+10°"}
                                            }
                                            Rule{}
                                            Caption{text: "TARGET POSE (PREVIEW ONLY)"}
                                        }
                                        sliders := Column{
                                            preset := DropDown{width: Fill height: 34 labels: ["Studio pose" "Extended" "Folded" "Custom pose"]}
                                            joint1 := Joint{text: "J1 · Base"}
                                            joint2 := Joint{text: "J2 · Shoulder" min: -132 max: 132}
                                            joint3 := Joint{text: "J3 · Elbow" min: -242 max: 3.5}
                                            joint4 := Joint{text: "J4 · Wrist roll"}
                                            joint5 := Joint{text: "J5 · Wrist pitch" min: -124 max: 124}
                                            joint6 := Joint{text: "J6 · Flange"}
                                        }
                                        live_target_actions := Column{
                                            visible: false spacing: 8
                                            Row{
                                                target_sync := Action{text: "Sync from live"}
                                                target_recorded := DropDown{width: Fill height: 34 labels: ["Load recorded…"]}
                                            }
                                            target_preview_info := Info{text: "Stage a target above, then press Move to Target."}
                                            Row{
                                                preview_target := Action{text: "Preview 3D"}
                                                move_to_target := Action{text: "Move to Target"}
                                            }
                                        }
                                    }
                                    ik_mode_panel := Column{
                                        visible: false spacing: 7
                                        ik_status := Info{text: "Drag cyan handle in 3D view or adjust sliders."}
                                        ik_live_actions := Column{
                                            visible: false spacing: 6
                                            ik_move := PrimaryAction{text: "Move IK Target"}
                                            ik_auto_move := CheckBoxFlat{text: "Auto-move on 3D release"}
                                            Row{
                                                ik_sync := Action{text: "Sync from live"}
                                                ik_preview := Action{text: "Preview 3D"}
                                            }
                                        }
                                        ik_orient_mode := Tabs{options: ["Position Only" "Keep Orientation"]}
                                        ik_live_readout := Info{text: "Flange X 0.0  Y 0.0  Z 0.0 mm"}
                                        Rule{}
                                        ik_live_jog := Column{
                                            visible: false spacing: 5
                                            Caption{text: "CARTESIAN JOG (MM / DEG)"}
                                            JogRow{
                                                ik_lbl_x := JogLabel{text: "X    0"}
                                                ik_x_m50 := JogBtn{text: "-50"}
                                                ik_x_m10 := JogBtn{text: "-10"}
                                                ik_x_p10 := JogBtn{text: "+10"}
                                                ik_x_p50 := JogBtn{text: "+50"}
                                            }
                                            JogRow{
                                                ik_lbl_y := JogLabel{text: "Y    0"}
                                                ik_y_m50 := JogBtn{text: "-50"}
                                                ik_y_m10 := JogBtn{text: "-10"}
                                                ik_y_p10 := JogBtn{text: "+10"}
                                                ik_y_p50 := JogBtn{text: "+50"}
                                            }
                                            JogRow{
                                                ik_lbl_z := JogLabel{text: "Z    0"}
                                                ik_z_m50 := JogBtn{text: "-50"}
                                                ik_z_m10 := JogBtn{text: "-10"}
                                                ik_z_p10 := JogBtn{text: "+10"}
                                                ik_z_p50 := JogBtn{text: "+50"}
                                            }
                                            JogRow{
                                                ik_lbl_r := JogLabel{text: "R   0°"}
                                                ik_r_m15 := JogBtn{text: "-15°"}
                                                ik_r_m5 := JogBtn{text: "-5°"}
                                                ik_r_p5 := JogBtn{text: "+5°"}
                                                ik_r_p15 := JogBtn{text: "+15°"}
                                            }
                                            JogRow{
                                                ik_lbl_p := JogLabel{text: "P   0°"}
                                                ik_p_m15 := JogBtn{text: "-15°"}
                                                ik_p_m5 := JogBtn{text: "-5°"}
                                                ik_p_p5 := JogBtn{text: "+5°"}
                                                ik_p_p15 := JogBtn{text: "+15°"}
                                            }
                                            JogRow{
                                                ik_lbl_yaw := JogLabel{text: "W   0°"}
                                                ik_y_m15 := JogBtn{text: "-15°"}
                                                ik_y_m5 := JogBtn{text: "-5°"}
                                                ik_y_p5 := JogBtn{text: "+5°"}
                                                ik_y_p15 := JogBtn{text: "+15°"}
                                            }
                                        }
                                        Rule{}
                                        Caption{text: "IK TARGET SLIDERS"}
                                        ik_x := CartSlider{text: "X (mm)"}
                                        ik_y := CartSlider{text: "Y (mm)"}
                                        ik_z := CartSlider{text: "Z (mm)" min: -400 max: 1250}
                                        ik_rpy_sliders := Column{
                                            spacing: 6
                                            ik_roll := RpySlider{text: "Roll (°)"}
                                            ik_pitch := RpySlider{text: "Pitch (°)" min: -89 max: 89}
                                            ik_yaw := RpySlider{text: "Yaw (°)"}
                                        }
                                    }
                                }
                                draw_panel := Column{
                                    visible: false spacing: 6
                                    Row{
                                        draw_manual := Action{text: "Hand-guide"}
                                        draw_go := PrimaryAction{text: "▶ Play"}
                                        draw_speed := DropDown{width: 78 height: 34 labels: ["10°/s" "30°/s" "60°/s" "120°/s" "180°/s"] selected_item: 1}
                                    }
                                    draw_motion_status := Info{text: "Press Hand-guide, touch 2–3 corners, then click ▶ Play."}
                                    Row{
                                        draw_c1 := Action{text: "Corner 1"}
                                        draw_c2 := Action{text: "Corner 2"}
                                        draw_c3 := Action{text: "Corner 3"}
                                    }
                                    draw_plane_info := Info{text: "Corner 1 = origin, Corner 2 = +X right, Corner 3 = +Y top (optional)."}
                                    Row{
                                        draw_shape := DropDown{width: Fill height: 34 labels: ["Circle" "Star" "Smiley" "Square" "Spiral" "MAKEPAD"] selected_item: 2}
                                        draw_preview := Action{width: 76 text: "Preview"}
                                        draw_clear := Action{width: 56 text: "Clear"}
                                    }
                                    draw_nudge_info := Info{text: "Touch offset: +0.0 mm  ·  Pen lift: 12 mm"}
                                    JogRow{
                                        draw_nudge_m2 := JogBtn{text: "-2 mm"}
                                        draw_nudge_m05 := JogBtn{text: "-0.5"}
                                        draw_nudge_p05 := JogBtn{text: "+0.5"}
                                        draw_nudge_p2 := JogBtn{text: "+2 mm"}
                                        draw_flip := JogBtn{text: "Flip Lift"}
                                    }
                                }
                                path_panel := Column{
                                    visible: false
                                    Title{text: "Pose sequence"}
                                    Info{text: "Record a series of poses, then scrub or play the simulated path. Clearance covers the bare arm and a 12 mm margin."}
                                    sequence := Info{text: "No poses recorded."}
                                    Row{
                                        record_pose := Action{text: "Record pose"}
                                        remove_pose := Action{text: "Undo pose"}
                                    }
                                    preview_path := Action{text: "Play preview"}
                                    scrub := Slider{width: Fill height: 34 text: "Scrub path" min: 0 max: 100 precision: 0}
                                }
                                sessions_panel := Column{
                                    visible: false spacing: 6
                                    Title{text: "Hand guiding"}
                                    capture_hint := Info{text: "Connect in Controller and enable Manual Mode to record."}
                                    capture_take := Action{text: "Record hand-guiding"}
                                    example := Action{text: "Open example study"}
                                    Rule{}
                                    Caption{text: "RECORDED SESSION"}
                                    take_list := DropDown{width: Fill height: 34 labels: ["No recordings"]}
                                    session_info := Info{}
                                    Rule{}
                                    Caption{text: "CLEARANCE EVENTS"}
                                    event_summary := Info{}
                                    event_controls := Column{
                                        event_list := DropDown{width: Fill height: 34 labels: ["Choose an event"]}
                                    }
                                }
                                zones_panel := Column{
                                    visible: false
                                    Title{text: "Workspace zones"}
                                    Info{text: "Enter opposite corners in base coordinates (mm), or capture the tool tip in Manual Mode. Zones apply to the 3D preview and live move checks."}
                                    zone_kind := Tabs{options: ["Keep-out" "Enclosure"]}
                                    Caption{text: "CORNER A  ·  X  Y  Z"}
                                    Row{
                                        corner_a := Field{empty_text: "X, Y, Z"}
                                        capture_a := Action{width: 80 text: "Capture A"}
                                    }
                                    Caption{text: "CORNER B  ·  X  Y  Z"}
                                    Row{
                                        corner_b := Field{empty_text: "X, Y, Z"}
                                        capture_b := Action{width: 80 text: "Capture B"}
                                    }
                                    add_zone := Action{text: "Add zone to preview"}
                                    Rule{}
                                    zone_list := DropDown{width: Fill height: 34 labels: ["No zones"]}
                                    zone_coords := Info{}
                                    remove_zone := Action{text: "Remove selected zone"}
                                }
                                control_panel := Column{
                                    visible: false
                                    Title{text: "Controller"}
                                    Info{text: "Connect to mirror measured joint angles. Keep the physical emergency stop in reach before enabling servos."}
                                    host := Field{empty_text: "Controller IP address"}
                                    connect := Action{text: "Connect over Ethernet"}
                                    details := Info{text: "Disconnected"}
                                    Rule{}
                                    Title{text: "Arm power & mode"}
                                    arm_mode_hint := Info{text: "Connect to clear errors, enable position mode, switch to manual hand-guiding, or disable servos."}
                                    Row{
                                        arm_enable := Action{text: "Enable (Pos)"}
                                        arm_manual := Action{text: "Manual mode"}
                                    }
                                    Row{
                                        arm_disable := Action{text: "Disable servos"}
                                        stop := DangerAction{text: "STOP"}
                                    }
                                    Rule{}
                                    Title{text: "Reduced speed"}
                                    limits := Info{text: "Connect to read the current limits."}
                                    slow := Action{text: "Apply slow limits"}
                                    Info{text: "Use the physical emergency stop for an emergency."}
                                }
                            }
                            Rule{}
                            camera_pane := RobotCameraView{width: Fill height: Fit}
                            Rule{}
                            Row{
                                save := Action{text: "Save study"}
                                load := Action{text: "Open saved study"}
                            }
                            notice := Info{text: "Study stored locally."}
                        }
                    }
                    Rule{}
                    RectView{
                        width: Fill height: 36 flow: Right align: Align{y: 0.5}
                        padding: Inset{left: 18 right: 18} draw_bg.color: #x182226
                        clearance := Info{text: "No enclosure defined."}
                    }
                }
            }
        }
    }
}
