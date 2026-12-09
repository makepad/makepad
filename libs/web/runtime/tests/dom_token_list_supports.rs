#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn eval(source: &str) -> String {
    let mut page = PageSession::with_transport(
        Size::new(800.0, 600.0),
        RuntimeConfig::default(),
        MockTransport::default(),
    );
    page.handle_command(
        PageCommand::LoadHtml {
            base_url: "https://page.test/".into(),
            html: "<!doctype html><html><body></body></html>".into(),
        },
        &mut FixedTextMeasurer,
    );
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    let events = page.handle_command(
        PageCommand::EvalJs { id: 1, source: source.into() },
        &mut FixedTextMeasurer,
    );
    for e in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
            assert!(ok, "JS threw {value} on: {source}");
            return value;
        }
    }
    panic!("missing EvalResult");
}

#[test]
fn iframe_sandbox_supports_all_whatwg_tokens_case_insensitively() {
    let script = r#"(() => {
        const expected = [
            "allow-downloads",
            "allow-forms",
            "allow-modals",
            "allow-orientation-lock",
            "allow-pointer-lock",
            "allow-popups",
            "allow-popups-to-escape-sandbox",
            "allow-presentation",
            "allow-same-origin",
            "allow-scripts",
            "allow-storage-access-by-user-activation",
            "allow-top-navigation",
            "allow-top-navigation-by-user-activation",
            "allow-top-navigation-to-custom-protocols",
        ];
        const sb = document.createElement("iframe").sandbox;
        for (const t of expected) {
            if (!sb.supports(t)) return "miss:" + t;
            if (!sb.supports(t.toUpperCase())) return "upper:" + t;
            const mixed = t[0].toUpperCase() + t.slice(1, 5) + t.slice(5).toUpperCase();
            if (!sb.supports(mixed)) return "mixed:" + t;
        }
        const unsupported = [
            "",
            "allow-scripts ",
            " allow-scripts",
            "allow-scripts allow-forms",
            "allow-everything",
            "allow-downloads-without-user-activation",
            "stylesheet",
            "render",
            "allow-scr\u0130pts",
        ];
        for (const u of unsupported) {
            if (sb.supports(u) !== false) return "bad:" + u;
        }
        return "ok";
    })()"#;
    assert_eq!(eval(script), "ok");
}

#[test]
fn rel_list_supports_link_anchor_area_svg_a_and_form_vocabularies() {
    let script = r#"(() => {
        const cases = [
            [
                document.createElement("link").relList,
                [
                    "alternate", "canonical", "dns-prefetch", "expect", "icon",
                    "manifest", "modulepreload", "next", "pingback", "preconnect",
                    "prefetch", "preload", "prev", "privacy-policy", "search",
                    "stylesheet", "terms-of-service",
                ],
                ["noopener", "noreferrer", "nofollow", "bookmark", "tag", "author", "unknown", "", "icon ", "\u0130con"],
            ],
            [
                document.createElement("a").relList,
                [
                    "alternate", "author", "bookmark", "external", "help",
                    "license", "next", "nofollow", "noopener", "noreferrer",
                    "opener", "prev", "privacy-policy", "search", "tag",
                    "terms-of-service",
                ],
                ["stylesheet", "preload", "canonical", "manifest", "dns-prefetch", "unknown", "", "bookmar\u212A"],
            ],
            [
                document.createElement("area").relList,
                [
                    "alternate", "author", "bookmark", "external", "help",
                    "license", "next", "nofollow", "noopener", "noreferrer",
                    "opener", "prev", "privacy-policy", "search", "tag",
                    "terms-of-service",
                ],
                ["stylesheet", "preload", "canonical", "unknown"],
            ],
            [
                document.createElementNS("http://www.w3.org/2000/svg", "a").relList,
                [
                    "alternate", "author", "bookmark", "external", "help",
                    "license", "next", "nofollow", "noopener", "noreferrer",
                    "opener", "prev", "privacy-policy", "search", "tag",
                    "terms-of-service",
                ],
                ["stylesheet", "preload", "unknown"],
            ],
            [
                document.createElement("form").relList,
                [
                    "external", "help", "license", "next", "nofollow",
                    "noopener", "noreferrer", "opener", "prev", "search",
                ],
                ["alternate", "author", "bookmark", "tag", "stylesheet", "privacy-policy", "terms-of-service", "unknown"],
            ],
        ];
        for (let i = 0; i < cases.length; i++) {
            const [list, good, bad] = cases[i];
            for (const t of good) {
                if (!list.supports(t)) return "miss:" + i + ":" + t;
                if (!list.supports(t.toUpperCase())) return "upper:" + i + ":" + t;
            }
            for (const u of bad) {
                if (list.supports(u) !== false) return "bad:" + i + ":" + u;
            }
        }
        return "ok";
    })()"#;
    assert_eq!(eval(script), "ok");
}

#[test]
fn blocking_supports_render_on_link_script_and_style() {
    let script = r#"(() => {
        for (const tag of ["link", "script", "style"]) {
            const b = document.createElement(tag).blocking;
            if (!b.supports("render")) return "miss:" + tag;
            if (!b.supports("RENDER") || !b.supports("ReNdEr")) return "case:" + tag;
            if (b.supports("parser") !== false) return "bad-parser:" + tag;
            if (b.supports("") !== false) return "bad-empty:" + tag;
            if (b.supports("render ") !== false) return "bad-ws:" + tag;
            b.add("render");
            if (document.createElement(tag).blocking.value !== "") return "isolation:" + tag;
            if (b.value !== "render" || !b.contains("render")) return "live:" + tag;
        }
        return "ok";
    })()"#;
    assert_eq!(eval(script), "ok");
}

#[test]
fn attributes_without_supported_vocabulary_throw_type_error() {
    let script = r#"(() => {
        const expectTypeError = (label, fn) => {
            try {
                fn();
                return "no-throw:" + label;
            } catch (e) {
                if (!(e instanceof TypeError)) return "wrong-err:" + label + ":" + e.name;
                return null;
            }
        };
        const div = document.createElement("div");
        const link = document.createElement("link");
        const output = document.createElement("output");
        const mathA = document.createElementNS("http://www.w3.org/1998/Math/MathML", "a");
        const iframe = document.createElement("iframe");
        const checks = [
            ["classList-token", () => div.classList.supports("foo")],
            ["classList-empty", () => div.classList.supports("")],
            ["classList-space", () => div.classList.supports("a b")],
            ["link-sizes", () => link.sizes.supports("any")],
            ["output-htmlFor", () => output.htmlFor.supports("x")],
            ["math-a-relList", () => mathA.relList.supports("noopener")],
            ["missing-arg", () => iframe.sandbox.supports()],
        ];
        for (const [label, fn] of checks) {
            const fail = expectTypeError(label, fn);
            if (fail) return fail;
        }
        // Calling supports() must not mutate DOM attributes or fire MutationObserver.
        let mutated = false;
        const mo = new MutationObserver(() => { mutated = true; });
        mo.observe(iframe, { attributes: true });
        if (!iframe.sandbox.supports("allow-scripts")) return "expected-true";
        if (iframe.hasAttribute("sandbox") || mutated) return "mutated";
        return "ok";
    })()"#;
    assert_eq!(eval(script), "ok");
}
