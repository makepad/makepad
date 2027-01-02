    use super::*;
    use crate::makepad_script::script;

    fn expanded(tracks: Vec<Track>) -> Vec<ExpandedTrack> {
        tracks
            .into_iter()
            .map(|track| ExpandedTrack {
                track,
                auto_fit: false,
            })
            .collect()
    }

    fn geometry(tracks: Vec<Track>, gap: f64, definite: Option<f64>) -> AxisGeometry {
        let tracks = expanded(tracks);
        resolve_axis(&tracks, &vec![true; tracks.len()], gap, definite, |_| None)
    }

    #[test]
    fn definite_tracks_resolve_fixed_percent_expression_fr_minmax_and_gaps() {
        let expression = SizeExprId(7);
        let tracks = expanded(vec![
            Track::Px(40.0),
            Track::Pct(0.25),
            Track::Expr(expression),
            Track::MinMax {
                min: TrackLen::Px(30.0),
                max: TrackLen::Fr(1.0),
            },
            Track::Fr(2.0),
        ]);
        let result = resolve_axis(&tracks, &[true; 5], 5.0, Some(300.0), |id| {
            (id == expression).then_some(20.0)
        });
        assert_eq!(&result.lengths[..3], &[40.0, 75.0, 20.0]);
        // 115 px remains after fixed minima and four gaps: 1fr + 2fr.
        assert!((result.lengths[3] - (30.0 + 115.0 / 3.0)).abs() < 1e-9);
        assert!((result.lengths[4] - 230.0 / 3.0).abs() < 1e-9);
        assert!((result.extent - 300.0).abs() < 1e-9);
    }

    #[test]
    fn oversubscription_zero_nonfinite_fr_and_minmax_normalization_are_safe() {
        let result = geometry(
            vec![
                Track::Px(90.0),
                Track::Pct(0.5),
                Track::Fr(0.0),
                Track::Fr(f64::NAN),
                Track::MinMax {
                    min: TrackLen::Px(40.0),
                    max: TrackLen::Px(10.0),
                },
            ],
            4.0,
            Some(100.0),
        );
        assert_eq!(result.lengths, vec![90.0, 50.0, 0.0, 0.0, 40.0]);
        assert_eq!(result.extent, 196.0);
        assert!(result.lengths.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn definite_minmax_grows_to_its_limit_before_fr_distribution() {
        let result = geometry(
            vec![
                Track::MinMax {
                    min: TrackLen::Px(10.0),
                    max: TrackLen::Px(50.0),
                },
                Track::Fr(1.0),
            ],
            0.0,
            Some(100.0),
        );
        assert_eq!(result.lengths, vec![50.0, 50.0]);

        let capped = geometry(
            vec![Track::MinMax {
                min: TrackLen::Px(50.0),
                max: TrackLen::Px(100.0),
            }],
            0.0,
            Some(300.0),
        );
        assert_eq!(capped.lengths, vec![100.0]);
        assert_eq!(capped.extent, 100.0);
    }

    #[test]
    fn expression_tracks_use_the_draw_store_without_a_second_evaluator() {
        let mut store = SizeExprStore::default();
        let id = store.intern_id("calc(25% + 10px)").unwrap();
        let result = resolve_axis(
            &expanded(vec![Track::Expr(id)]),
            &[true],
            0.0,
            Some(200.0),
            |id| {
                Some(store.eval(
                    id,
                    SizeExprContext {
                        parent: 200.0,
                        ..Default::default()
                    },
                ))
            },
        );
        assert_eq!(result.lengths, vec![60.0]);
        assert!(store.requires_parent_or_container(id));
        let viewport = store.intern_id("10vw").unwrap();
        assert!(!store.requires_parent_or_container(viewport));
        let tracks = expanded(vec![Track::Expr(id), Track::Expr(viewport)]);
        assert!(axis_has_indefinite_share(&tracks, |id| {
            !store.requires_parent_or_container(id)
        }));
    }

    #[test]
    fn numeric_and_arithmetic_repeats_expand_with_limits() {
        let numeric = vec![Track::Repeat {
            mode: RepeatMode::Count(3),
            min: TrackLen::Px(20.0),
            max: TrackLen::Fr(1.0),
        }];
        let mut output = Vec::new();
        expand_tracks(&numeric, 5.0, Some(100.0), |_| None, &mut output);
        assert_eq!(output.len(), 3);

        let auto = vec![
            Track::Px(20.0),
            Track::Repeat {
                mode: RepeatMode::AutoFill,
                min: TrackLen::Px(30.0),
                max: TrackLen::Fr(1.0),
            },
        ];
        expand_tracks(&auto, 5.0, Some(130.0), |_| None, &mut output);
        assert_eq!(output.len(), 4); // 20 + 3*30 + three 5px gaps = 125

        // A declared count is honoured whole: past the old 4096-track cap.
        let many = vec![Track::Repeat {
            mode: RepeatMode::Count(5_000),
            min: TrackLen::Px(1.0),
            max: TrackLen::Px(1.0),
        }];
        expand_tracks(&many, 0.0, Some(1.0), |_| None, &mut output);
        assert_eq!(output.len(), 5_000);

        let multiple_auto = vec![
            Track::Repeat {
                mode: RepeatMode::AutoFill,
                min: TrackLen::Px(40.0),
                max: TrackLen::Fr(1.0),
            },
            Track::Repeat {
                mode: RepeatMode::AutoFill,
                min: TrackLen::Px(30.0),
                max: TrackLen::Fr(1.0),
            },
        ];
        expand_tracks(&multiple_auto, 5.0, Some(200.0), |_| None, &mut output);
        assert_eq!(output.len(), 5);
        let minimum_extent = output
            .iter()
            .map(|track| track_minimum(&track.track, Some(200.0), &mut |_| None))
            .sum::<f64>()
            + 5.0 * output.len().saturating_sub(1) as f64;
        assert!(minimum_extent <= 200.0);

        let definite_max = vec![Track::Repeat {
            mode: RepeatMode::AutoFill,
            min: TrackLen::Px(30.0),
            max: TrackLen::Px(100.0),
        }];
        expand_tracks(&definite_max, 0.0, Some(300.0), |_| None, &mut output);
        assert_eq!(output.len(), 3);
        assert_eq!(
            resolve_axis(&output, &[true; 3], 0.0, Some(300.0), |_| None).lengths,
            vec![100.0; 3]
        );
    }

    #[test]
    fn auto_fit_collapses_unused_repetitions_without_reindexing_later_tracks() {
        let tracks = vec![
            ExpandedTrack {
                track: Track::Px(20.0),
                auto_fit: false,
            },
            ExpandedTrack {
                track: Track::Px(30.0),
                auto_fit: true,
            },
            ExpandedTrack {
                track: Track::Px(30.0),
                auto_fit: true,
            },
            ExpandedTrack {
                track: Track::Px(40.0),
                auto_fit: false,
            },
        ];
        let result = resolve_axis(
            &tracks,
            &[true, true, false, true],
            5.0,
            Some(200.0),
            |_| None,
        );
        assert_eq!(result.lengths, vec![20.0, 30.0, 0.0, 40.0]);
        assert_eq!(result.offsets, vec![0.0, 25.0, 55.0, 60.0]);
        assert_eq!(result.extent, 100.0);
    }

    #[test]
    fn indefinite_axes_expand_auto_once_and_zero_shares_but_keep_minima() {
        let declared = vec![Track::Repeat {
            mode: RepeatMode::AutoFit,
            min: TrackLen::Px(25.0),
            max: TrackLen::Fr(1.0),
        }];
        let mut output = Vec::new();
        expand_tracks(&declared, 4.0, None, |_| None, &mut output);
        assert_eq!(output.len(), 1);
        let result = geometry(
            vec![
                Track::Pct(0.5),
                Track::Fr(1.0),
                Track::MinMax {
                    min: TrackLen::Px(25.0),
                    max: TrackLen::Fr(1.0),
                },
            ],
            4.0,
            None,
        );
        assert_eq!(result.lengths, vec![0.0, 0.0, 25.0]);
        assert_eq!(result.extent, 33.0);
    }

    #[test]
    fn unsupported_intrinsic_spellings_are_rejected_transactionally() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            assert!(parse_track(vm, "auto").is_err());
            assert!(parse_track(vm, "minmax(min-content, 1fr)").is_err());
            assert!(parse_track(vm, "repeat(auto-fill, 20px)").is_err());
            assert_eq!(parse_track(vm, "25%").unwrap(), Track::Pct(0.25));
            assert_eq!(parse_track(vm, "2fr").unwrap(), Track::Fr(2.0));
        });
    }

    #[test]
    fn grid_and_flattened_cell_metadata_parse_through_the_public_dsl() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut grid = cx.with_vm(|vm| {
            let value = vm.eval(script! {
                use mod.prelude.widgets.*
                Grid{
                    width: 320 height: Fit
                    columns: ["70px", "25%", "1fr", "minmax(20px, 2fr)"]
                    rows: ["repeat(2, minmax(30px, 1fr))"]
                    areas: ["hero hero . ."]
                    first := View{
                        cell: CellPlacement{
                            area: @hero
                            col_span: 2
                            justify_self: CellAlign.Center
                        }
                    }
                    View{}
                }
            });
            Grid::script_from_value(vm, value)
        });
        assert_eq!(grid.columns.len(), 4);
        assert_eq!(grid.rows.len(), 1);
        assert_eq!(grid.children.len(), 2);
        assert_eq!(grid.children[0].0, id!(first));
        let child_walk = grid.children[0].1.walk(&mut cx);
        let cell = child_walk.cell.unwrap();
        assert_eq!(cell.area, id!(hero));
        assert_eq!(cell.col_span, 2);
        assert_eq!(cell.justify_self, Some(CellAlign::Center));
        assert_eq!(grid.area_map[&id!(hero)].col_span, 2);

        cx.with_vm(|vm| {
            let invalid = vm.eval(script! {
                use mod.prelude.widgets.*
                Grid{columns: ["auto"]}
            });
            grid.script_apply(vm, &Apply::Reload, &mut Scope::empty(), invalid);
        });
        assert_eq!(grid.columns.len(), 4);
        assert_eq!(grid.columns[0], Track::Px(70.0));
    }

    #[test]
    fn named_areas_require_nonragged_rectangles() {
        let (areas, diagnostics) = parse_named_areas(&[
            "head head side".into(),
            "main main side".into(),
        ]);
        assert!(diagnostics.is_empty());
        assert_eq!(
            areas[&LiveId::from_str("main")],
            Placement {
                col: 0,
                row: 1,
                col_span: 2,
                row_span: 1,
            }
        );

        let (ragged, diagnostics) =
            parse_named_areas(&["a a".into(), "a".into()]);
        assert!(ragged.is_empty());
        assert_eq!(diagnostics.len(), 1);

        let (non_rectangular, diagnostics) =
            parse_named_areas(&["a a".into(), "a .".into()]);
        assert!(!non_rectangular.contains_key(&LiveId::from_str("a")));
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn explicit_overlap_is_allowed_and_auto_placement_avoids_full_spans() {
        let overlap = Placement {
            col: 0,
            row: 0,
            col_span: 2,
            row_span: 2,
        };
        let mut occupancy = Occupancy::default();
        occupancy.occupy(overlap);
        occupancy.occupy(overlap);
        assert_eq!(taken(&occupancy), 4);

        let placed = auto_place(&mut occupancy, (3, 2), &[item(2, 1)], AutoFlow::Row);
        assert_eq!(placed, [Placement { col: 0, row: 2, col_span: 2, row_span: 1 }]);
    }

    /// How many cells `occupancy` holds.
    fn taken(occupancy: &Occupancy) -> usize {
        occupancy.rows.iter().map(|row| row.count_ones() as usize).sum::<usize>() + occupancy.far.len()
    }

    /// The first 64 columns are bits and the rest are a set; a span across the two is one span.
    #[test]
    fn occupancy_holds_spans_on_both_sides_of_the_bit_columns() {
        let at = |col, row, col_span, row_span| Placement { col, row, col_span, row_span };
        let mut occupancy = Occupancy::default();
        occupancy.occupy(at(62, 1, 4, 2));
        // A cell far out costs no rows of bits.
        occupancy.occupy(at(1_000_000, 1_000_000, 1, 1));
        assert_eq!((taken(&occupancy), occupancy.rows.len()), (9, 3));
        for (col, row) in [(62, 1), (63, 2), (64, 1), (65, 2), (1_000_000, 1_000_000)] {
            assert!(occupancy.contains((row, col)) && !occupancy.is_free(at(col, row, 1, 1)), "{col}, {row}");
        }
        for free in [at(61, 1, 1, 2), at(66, 1, 9, 2), at(0, 0, 200, 1), at(0, 3, 200, 9)] {
            assert!(occupancy.is_free(free), "{free:?}");
        }
        assert!(!occupancy.contains((0, 62)) && !occupancy.contains((9, 9)));
        assert!(!occupancy.is_free(at(0, 0, 63, 2)) && !occupancy.is_free(at(65, 0, 1, 2)));

        occupancy.clear();
        occupancy.occupy(at(0, 0, 64, 1));
        assert_eq!((taken(&occupancy), occupancy.far.len()), (64, 0));

        // Automatic placement in a grid wider than the bits goes on into the far columns.
        occupancy.clear();
        let placed = auto_place(&mut occupancy, (70, 1), &[item(63, 1), item(3, 1), item(5, 1), item(4, 1)], AutoFlow::Row);
        assert_eq!(placed, [at(0, 0, 63, 1), at(63, 0, 3, 1), at(0, 1, 5, 1), at(66, 0, 4, 1)]);
    }

    fn item(col_span: usize, row_span: usize) -> AutoItem {
        AutoItem { col_span, row_span, fixed_col: None, fixed_row: None }
    }

    /// Places `items` automatically, one after the other, as `prepare_placements` does once the
    /// explicit items hold their cells.
    fn auto_place(
        occupancy: &mut Occupancy,
        grid: (usize, usize),
        items: &[AutoItem],
        flow: AutoFlow,
    ) -> Vec<Placement> {
        let mut cursor = AutoCursor::default();
        items
            .iter()
            .map(|item| {
                let placement = find_auto_placement(occupancy, grid, *item, flow, &mut cursor);
                occupancy.occupy(placement);
                cursor.advance(occupancy, flow);
                placement
            })
            .collect()
    }

    #[test]
    fn row_and_column_auto_flow_are_stable() {
        let mut occupancy = Occupancy::default();
        let placed = auto_place(&mut occupancy, (2, 2), &[item(1, 1), item(1, 1)], AutoFlow::Row);
        assert_eq!(placed.iter().map(|p| (p.col, p.row)).collect::<Vec<_>>(), [(0, 0), (1, 0)]);

        occupancy.clear();
        occupancy.occupy(placed[0]);
        let column = auto_place(&mut occupancy, (2, 2), &[item(1, 1)], AutoFlow::Column);
        assert_eq!((column[0].col, column[0].row), (0, 1));
    }

    /// Placement never stops: the old caps (4096 tracks, 65,536 cells) dropped every child past
    /// them. 66,000 items in a four-column grid reach row 16,499 and cover 66,000 cells; a span
    /// taller than both caps is held whole, the dense flow still fills the hole beside it, and an
    /// item too wide for that hole goes below the span; implicit tracks grow to any count.
    #[test]
    fn placement_never_stops_past_the_old_caps() {
        let mut occupancy = Occupancy::default();
        let placed = auto_place(&mut occupancy, (4, 1), &vec![item(1, 1); 66_000], AutoFlow::Row);
        assert_eq!(placed.last(), Some(&Placement { col: 3, row: 16_499, col_span: 1, row_span: 1 }));
        assert_eq!(taken(&occupancy), 66_000);

        let mut occupancy = Occupancy::default();
        occupancy.occupy(Placement { col: 0, row: 0, col_span: 1, row_span: 70_000 });
        let placed = auto_place(&mut occupancy, (2, 70_000), &[item(1, 1), item(2, 1)], AutoFlow::Row);
        assert_eq!(placed, [
            Placement { col: 1, row: 0, col_span: 1, row_span: 1 },
            Placement { col: 0, row: 70_000, col_span: 2, row_span: 1 },
        ]);
        assert_eq!(taken(&occupancy), 70_003);

        let mut tracks = Vec::new();
        append_implicit(&mut tracks, 5_000, 17.0);
        assert_eq!(tracks.len(), 5_000);
        assert!(tracks.iter().all(|track| track.track == Track::Px(17.0)));
    }

    #[test]
    fn empty_declared_tracks_and_fit_extent_are_preserved() {
        let result = geometry(
            vec![Track::Px(10.0), Track::Px(20.0), Track::Px(30.0)],
            3.0,
            None,
        );
        assert_eq!(result.lengths.len(), 3);
        assert_eq!(result.extent, 66.0);
        assert_eq!(result.offsets, vec![0.0, 13.0, 36.0]);
    }

    #[test]
    fn cell_alignment_stretch_margins_overrides_and_clipping_match_contract() {
        let authored = Walk {
            abs_pos: Some(dvec2(900.0, 900.0)),
            width: Size::Fixed(25.0),
            height: Size::Fixed(30.0),
            margin: Inset {
                left: 2.0,
                right: 3.0,
                top: 4.0,
                bottom: 6.0,
            },
            ..Default::default()
        };
        let stretched = child_walk_in_cell(
            authored,
            dvec2(100.0, 80.0),
            CellAlign::Stretch,
            CellAlign::Stretch,
        );
        assert_eq!(stretched.abs_pos, None);
        assert_eq!(stretched.width, Size::Fixed(95.0));
        assert_eq!(stretched.height, Size::Fixed(70.0));

        for (align, factor) in [
            (CellAlign::Start, 0.0),
            (CellAlign::Center, 0.5),
            (CellAlign::End, 1.0),
        ] {
            let preserved = child_walk_in_cell(authored, dvec2(100.0, 80.0), align, align);
            assert_eq!(preserved.width, authored.width);
            assert_eq!(preserved.height, authored.height);
            assert_eq!(cell_layout(align, align).align.x, factor);
            assert_eq!(cell_layout(align, align).align.y, factor);
        }
        let cell = cell_layout(CellAlign::Center, CellAlign::End);
        assert!(!cell.clip_x && !cell.clip_y);
        assert_eq!(cell.flow, Flow::Overlay);
    }

    #[test]
    fn spans_include_internal_gaps_and_auto_fit_collapsed_tracks() {
        let geometry = AxisGeometry {
            lengths: vec![20.0, 0.0, 30.0],
            offsets: vec![0.0, 25.0, 25.0],
            extent: 55.0,
        };
        assert_eq!(span_length(&geometry, 0, 3), 55.0);
        assert_eq!(span_length(&geometry, 2, 1), 30.0);
    }

    #[test]
    fn oversized_child_is_not_cell_clipped_and_only_obeys_the_grid_clip() {
        use crate::makepad_draw::cx_draw::CxDraw;

        fn make_grid(cx: &mut Cx, clip: bool) -> Grid {
            cx.with_vm(|vm| {
                let source = script! {
                    use mod.prelude.widgets.*
                    Grid{
                        width: 100 height: 40
                        clip_x: #(clip) clip_y: false
                        justify_items: CellAlign.Start
                        columns: ["50px"] rows: ["40px"]
                        child := View{width: 160 height: 20}
                    }
                };
                let value = vm.eval(source);
                Grid::script_from_value(vm, value)
            })
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut clipped = make_grid(&mut cx, true);
        let mut unclipped = make_grid(&mut cx, false);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(300.0, 100.0));
        let mut draw_list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(dvec2(300.0, 100.0), Layout::flow_overlay());
        assert!(clipped
            .draw_walk(&mut cx2d, &mut Scope::empty(), clipped.walk)
            .is_done());
        let clipped_area = clipped.children[0].1.area();
        assert!(unclipped
            .draw_walk(
                &mut cx2d,
                &mut Scope::empty(),
                unclipped.walk.with_abs_pos(dvec2(120.0, 0.0)),
            )
            .is_done());
        let unclipped_area = unclipped.children[0].1.area();
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(&pass);
        drop(cx2d);
        drop(draw);

        assert_eq!(clipped_area.rect(&cx).size.x, 160.0);
        assert_eq!(unclipped_area.rect(&cx).size.x, 160.0);
        let clipped_values = match clipped_area {
            Area::Rect(area) => {
                let value = &cx.draw_lists[area.draw_list_id].rect_areas[area.rect_id];
                (value.rect, value.draw_clip)
            }
            _ => panic!("expected a rect area"),
        };
        let unclipped_values = match unclipped_area {
            Area::Rect(area) => {
                let value = &cx.draw_lists[area.draw_list_id].rect_areas[area.rect_id];
                (value.rect, value.draw_clip)
            }
            _ => panic!("expected a rect area"),
        };
        let raw_clipped = clipped_values.0.clip(clipped_values.1);
        let raw_unclipped = unclipped_values.0.clip(unclipped_values.1);
        assert_eq!(raw_clipped.size.x, 100.0);
        assert_eq!(raw_unclipped.size.x, 160.0);
    }

    #[test]
    fn yielding_child_resumes_in_the_same_cell_and_nested_grid_draws() {
        use crate::makepad_draw::cx_draw::CxDraw;

        fn assert_widget<T: Widget>() {}
        assert_widget::<Grid>();

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut grid = cx.with_vm(|vm| {
            let value = vm.eval(script! {
                use mod.prelude.widgets.*
                Grid{
                    columns: ["80px", "1fr"]
                    rows: ["40px"]
                    hidden := View{
                        visible: false
                        cell: CellPlacement{col: 1 row: 1}
                    }
                    step := TurtleStep{cell: CellPlacement{col: 1 row: 1}}
                    nested := Grid{
                        cell: CellPlacement{col: 2 row: 1}
                        columns: ["20px"] rows: ["20px"]
                        View{}
                    }
                }
            });
            Grid::script_from_value(vm, value)
        });
        let pass = DrawPass::new(&mut cx);
        let mut draw_list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(dvec2(200.0, 100.0), Layout::default());
        assert!(grid
            .draw_walk(
                &mut cx2d,
                &mut Scope::empty(),
                Walk::fixed(200.0, 100.0),
            )
            .is_step());
        assert_eq!(grid.placements[0], None);
        let Some(DrawState::Drawing {
            child_index,
            cell_open,
        }) = grid.draw_state.get()
        else {
            panic!("Grid lost its yielding draw state")
        };
        assert_eq!(child_index, 1);
        assert!(cell_open);
        assert!(grid
            .draw_walk(
                &mut cx2d,
                &mut Scope::empty(),
                Walk::fixed(200.0, 100.0),
            )
            .is_done());
        assert!(grid.draw_state.get().is_none());
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(&pass);
    }
