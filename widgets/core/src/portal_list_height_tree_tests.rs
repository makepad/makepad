    use super::{ranges_minus, SkippedRanges, HeightTree};

    /// Checks every prefix sum against a plain vector of the same heights.
    fn assert_matches(tree: &HeightTree, heights: &[f64]) {
        let mut sum = 0.0;
        for (i, h) in heights.iter().enumerate() {
            sum += h;
            assert!((tree.prefix_sum(i) - sum).abs() < 1e-6, "prefix_sum({i}) = {} != {sum}", tree.prefix_sum(i));
            assert!((tree.point_query(i) - h).abs() < 1e-6, "point_query({i})");
        }
        assert!((tree.total() - sum).abs() < 1e-6, "total {} != {sum}", tree.total());
    }

    #[test]
    fn forgetting_a_height_goes_back_to_the_default() {
        let mut tree = HeightTree::new(4, 20.0);
        tree.update(1, 50.0);
        tree.forget(1);
        assert_matches(&tree, &[20.0; 4]);
        // ...and from then on, item 1 changes along with the default height.
        tree.update_default_height(30.0);
        assert_matches(&tree, &[30.0; 4]);
    }

    #[test]
    fn drawing_jumps_over_whole_skipped_ranges() {
        // Ranges can touch, and empty ones don't count.
        let skipped = SkippedRanges(vec![2..4, 4..6, 8..8, 9..12]);
        assert_eq!([0, 1, 6, 7, 8, 12].map(|id| skipped.next_unskipped_after(id)), [1, 6, 7, 8, 12, 13]);
        assert_eq!([1, 2, 6, 9, 12, 13].map(|id| skipped.prev_unskipped_before(id)), [0, 1, 1, 8, 8, 12]);
        // If every item above is skipped, going up stops at the very first item.
        let skipped = SkippedRanges(vec![0..3, 5..6]);
        assert_eq!([3, 6].map(|id| skipped.prev_unskipped_before(id)), [0, 4]);
    }

    #[test]
    fn skipped_items_take_up_no_space() {
        let mut tree = HeightTree::new(8, 20.0);
        tree.update(2, 50.0);
        tree.update(5, 40.0);
        let mut skipped = SkippedRanges::default();
        skipped.set(&[1..3, 5..7], 0, Some(&mut tree));
        assert_matches(&tree, &[20.0, 0.0, 0.0, 20.0, 20.0, 0.0, 0.0, 20.0]);
        // When item 2 stops being skipped, it goes back to the default height, not its old 50...
        skipped.set(&[1..2, 4..7], 0, Some(&mut tree));
        assert_matches(&tree, &[20.0, 0.0, 20.0, 20.0, 0.0, 0.0, 0.0, 20.0]);
        // ...and then changes along with the default height, while skipped items stay at zero.
        tree.update_default_height(30.0);
        assert_matches(&tree, &[30.0, 0.0, 30.0, 30.0, 0.0, 0.0, 0.0, 30.0]);
        // The tree's first item can be a later one in the list.
        let mut tree = HeightTree::new(4, 20.0);
        SkippedRanges::default().set(&[1..3, 5..9], 2, Some(&mut tree));
        assert_matches(&tree, &[0.0, 20.0, 20.0, 0.0]);
    }

    #[test]
    fn skipped_items_stay_skipped_as_the_tree_grows_or_shrinks() {
        // Ranges can be set before the tree has their items.
        // Those items take up no space once the tree grows to include them.
        let mut skipped = SkippedRanges::default();
        skipped.set(&[1..2, 3..6], 0, None);
        let mut tree = HeightTree::new(0, 20.0);
        skipped.resize_tree(&mut tree, 0, 4);
        assert_matches(&tree, &[20.0, 0.0, 20.0, 0.0]);
        skipped.resize_tree(&mut tree, 0, 8);
        assert_matches(&tree, &[20.0, 0.0, 20.0, 0.0, 0.0, 0.0, 20.0, 20.0]);
        // Shrinking starts the tree over, but what's skipped stays skipped...
        tree.update(2, 50.0);
        skipped.resize_tree(&mut tree, 0, 5);
        assert_matches(&tree, &[20.0, 0.0, 20.0, 0.0, 0.0]);
        // ...and those items still go back to the default height when they stop being skipped.
        skipped.set(&[0..1, 4..5], 0, Some(&mut tree));
        assert_matches(&tree, &[0.0, 20.0, 20.0, 20.0, 0.0]);
    }

    #[test]
    fn editing_heights_in_place_gives_each_one_and_sums_them_back_up() {
        let heights: Vec<f64> = (0..37).map(|i| (i * 7 % 13) as f64 * 10.0).collect();
        let mut tree = HeightTree::new(heights.len(), 20.0);
        for (i, &height) in heights.iter().enumerate() {
            tree.update(i, height);
        }
        tree.edit_heights(|seen, _| assert!(seen.iter().zip(&heights).all(|(a, b)| (a - b).abs() < 1e-6)));
        assert_matches(&tree, &heights);
        // Starting over puts every item at the default height before `edit` changes any.
        tree.reset(5, |seen, measured| {
            assert!(seen.iter().all(|&height| height == 20.0) && !measured.contains(&true));
            seen[1] = 0.0;
            measured[1] = true;
        });
        assert_matches(&tree, &[20.0, 0.0, 20.0, 20.0, 20.0]);
        HeightTree::new(0, 20.0).edit_heights(|seen, measured| assert!(seen.is_empty() && measured.is_empty()));
    }

    #[test]
    fn moving_lots_of_skipped_ranges_rebuilds_the_tree_the_same() {
        // Like items getting added before every skipped range, which moves them all.
        let mut heights = vec![20.0; 64];
        let mut tree = HeightTree::new(64, 20.0);
        for i in (0..64).step_by(5) {
            heights[i] = 30.0 + i as f64;
            tree.update(i, heights[i]);
        }
        let old_ranges: Vec<_> = (0..60).step_by(10).map(|start| start + 1..start + 4).collect();
        let mut skipped = SkippedRanges::default();
        skipped.set(&old_ranges, 0, Some(&mut tree));
        for range in &old_ranges {
            heights[range.clone()].fill(0.0);
        }
        assert_matches(&tree, &heights);
        let new_ranges: Vec<_> = old_ranges.iter().map(|range| range.start + 3..range.end + 3).collect();
        skipped.set(&new_ranges, 0, Some(&mut tree));
        // Items that aren't skipped anymore go back to the default height, like when they change one at a time.
        for range in ranges_minus(&old_ranges, &new_ranges) {
            heights[range].fill(20.0);
        }
        for range in &new_ranges {
            heights[range.clone()].fill(0.0);
        }
        assert_matches(&tree, &heights);
        tree.update_default_height(40.0);
        let unmeasured = |i: usize| !i.is_multiple_of(5) && !new_ranges.iter().any(|range| range.contains(&i));
        for (_, height) in heights.iter_mut().enumerate().filter(|&(i, _)| unmeasured(i)) {
            *height = 40.0;
        }
        assert_matches(&tree, &heights);
        // A small change updates just those items, the same way.
        skipped.set(&new_ranges[..new_ranges.len() - 1], 0, Some(&mut tree));
        heights[new_ranges[new_ranges.len() - 1].clone()].fill(40.0);
        assert_matches(&tree, &heights);
    }

    #[test]
    fn ranges_minus_cuts_out_overlaps() {
        assert_eq!(ranges_minus(&[0..10, 12..14], &[2..4, 6..7, 13..20]), vec![0..2, 4..6, 7..10, 12..13]);
        assert_eq!(ranges_minus(&[0..3, 5..8, 10..12], &[2..6, 11..20]), vec![0..2, 6..8, 10..11]);
        assert!(ranges_minus(&[3..5, 6..7], &[0..10, 11..12]).is_empty());
        assert_eq!(ranges_minus(&[3..5, 6..7], &[]), vec![3..5, 6..7]);
    }

    /// Growing the tree must keep every height measured before the growth.
    #[test]
    fn resize_keeps_measured_heights() {
        for (old_size, new_size) in [(50, 100), (20, 70), (100, 150), (127, 128), (5, 8), (5, 6), (9, 10), (1, 2), (3, 1000)] {
            let mut tree = HeightTree::new(old_size, 80.0);
            let mut heights = vec![80.0; old_size];
            for i in (0..old_size).step_by(3) {
                heights[i] = 20.0 + i as f64;
                assert!(tree.update(i, heights[i]));
            }
            tree.resize(new_size);
            heights.resize(new_size, 80.0);
            assert_matches(&tree, &heights);

            // Measuring after the growth still lands on the right item.
            let i = new_size - 1;
            heights[i] = 200.0;
            tree.update(i, 200.0);
            assert_matches(&tree, &heights);
            assert_eq!(tree.find_position(heights[..i].iter().sum::<f64>() + 1.0).0, i);
        }
    }

    #[test]
    fn resize_shrink_rebuilds_with_the_default() {
        let mut tree = HeightTree::new(10, 30.0);
        tree.update(2, 100.0);
        tree.resize(4);
        assert_matches(&tree, &[30.0; 4]);
    }
