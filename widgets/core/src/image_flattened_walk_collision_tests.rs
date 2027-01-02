
    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;

    #[test]
    fn image_exposes_walk_bounds_and_distinct_placeholder_dimensions() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            Image::script_proto(vm);
            let props = &vm.heap()
                .registered_type(Image::script_type_id_static())
                .unwrap()
                .props
                .props;
            for field in [
                id!(min_width),
                id!(max_width),
                id!(min_height),
                id!(max_height),
                id!(aspect),
                id!(placeholder_width),
                id!(placeholder_height),
            ] {
                assert!(props.contains_key(&field), "missing flattened/reflected field {field:?}");
            }
        });
        });
    }
