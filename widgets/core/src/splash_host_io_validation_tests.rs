    use super::*;

    #[test]
    fn validation_scratch_is_removed_on_drop() {
        let scratch = ValidationScratch::new(MAIN_SPLASH_VM_ID).unwrap();
        let path = scratch.0.clone();
        std::fs::write(path.join("private.json"), "private").unwrap();
        assert!(path.join("private.json").exists());
        drop(scratch);
        assert!(!path.exists());
    }

    #[test]
    fn host_io_validation_blocks_resources_and_has_only_empty_storage() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        assert!(validate_splash_body(&mut cx, "Label{text: \"safe\"}", false).is_empty(), "a safe widget validates");
        assert!(!validate_splash_body(&mut cx, "let resource = http_resource(\"http://127.0.0.1:9/private\")", false).is_empty(), "offline validation refuses HTTP resources");
        assert!(!validate_splash_body(&mut cx, "let resource = file_resource(\"/private\")", false).is_empty(), "offline validation refuses file resources");
        let source = r#"use mod.std.assert
            assert(!fs.exists("/items.json"))
            fs.write("/items.json", "validation only")
            assert(fs.read("/items.json") == "validation only")
            Label{text: "safe"}
        "#;
        let errors = validate_splash_body(&mut cx, source, false);
        assert!(errors.is_empty(), "{errors:?}");
        let errors = validate_splash_body(&mut cx, source, false);
        assert!(errors.is_empty(), "a second validation must have fresh storage: {errors:?}");
    }

    #[test]
    fn host_io_validation_removes_its_storage_and_host_requests() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let source = r#"fs.write("/items.json", "validation only")
            mod.host.request("network.http", {url: "https://example.invalid/"}, fn(result) {
                mod.observed = result.is_ok
            })
            Label{text: "safe"}
        "#;
        let errors = validate_splash_body(&mut cx, source, false);
        assert!(errors.is_empty(), "the hosted body must validate with its storage write and request: {errors:?}");
        let jail = LAST_VALIDATION_JAIL.with_borrow_mut(Option::take).expect("validation had a jail");
        assert!(!jail.exists(), "validation left its jail behind");
        assert!(crate::splash_host::take_splash_host_requests().is_empty(), "validation leaked a host request");
        assert!(crate::splash_host::callbacks_are_empty(), "validation left a host callback in the bridge");
    }
