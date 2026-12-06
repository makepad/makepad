    /// The reported-line offsets match the prefix the UI domain makes.
    #[test]
    fn the_prefix_line_counts_match_the_domain_prefix() {
        assert_eq!(super::splash_prefix(false).matches('\n').count() as u32, super::SPLASH_PREFIX_LINES);
        assert_eq!(super::splash_prefix(true).matches('\n').count() as u32, super::SPLASH_NET_PREFIX_LINES);
    }
