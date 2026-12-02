//! The SVG fuzz target. Picture bytes that `looks_like_svg` (a board card's picture, a Markdown
//! image) go to `parse_svg`, and drawing asks the document for its size, bounds and animations.
//! The seeds include `<g>` nested 1, 100 and 5000 deep, run on the app thread's 8 MiB stack.

use makepad_fuzz::{gen, Rng, Target};
use makepad_svg::document::SvgNode;
use makepad_svg::parse::MAX_GROUP_DEPTH;
use makepad_svg::parse_svg;

fn run_svg(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let doc = parse_svg(&text);
    let _ = doc.logical_size();
    let _ = doc.compute_bounds();
    let _ = doc.has_animations();
    // However deep the input nests, no path from the root holds more than the bound (explicit
    // stack, so the check itself cannot overflow).
    let mut stack: Vec<(&SvgNode, usize)> = doc.root.iter().map(|n| (n, 0)).collect();
    while let Some((node, depth)) = stack.pop() {
        if let SvgNode::Group(g) = node {
            assert!(depth < MAX_GROUP_DEPTH, "a group nests past {MAX_GROUP_DEPTH} levels");
            stack.extend(g.children.iter().map(|n| (n, depth + 1)));
        }
    }
}

const RECT: &[u8] = br#"<rect x="1" y="1" width="2" height="2"/>"#;

fn nested(depth: usize) -> Vec<u8> {
    let mut out = b"<svg viewBox=\"0 0 10 10\">".to_vec();
    gen::nest(b"<g>", b"</g>", RECT, depth, &mut out);
    out.extend_from_slice(b"</svg>");
    out
}

fn svg_seeds(out: &mut Vec<Vec<u8>>) {
    for seed in [
        r##"<svg width="10" height="10"><rect x="1" y="1" width="8" height="8" rx="2" fill="red"/></svg>"##,
        r##"<?xml version="1.0"?><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10" stroke="#00f" stroke-width="2" fill="none"/><ellipse cx="5" cy="5" rx="3" ry="1"/></svg>"##,
        r##"<svg viewBox="0 0 24 24"><path d="M2 2 L10 2 H20 V20 C1 2 3 4 5 6 S7 8 9 10 Q1 1 2 2 T4 4 A5 5 30 1 0 10 10 Z m1 1 l2 2 h1 v1 c1 1 1 1 1 1 s1 1 1 1 q1 1 1 1 t1 1 a1 1 0 0 1 1 1 z"/></svg>"##,
        r##"<svg viewBox="0 0 10 10"><polygon points="0,0 5,10 10,0"/><polyline points="1 1 2 2 3 1" stroke="black"/><line x1="0" y1="0" x2="10" y2="10"/></svg>"##,
        r##"<svg viewBox="0 0 10 10"><g transform="translate(1,2) scale(2) rotate(45 5 5) skewX(10) skewY(5) matrix(1 0 0 1 0 0)" opacity="0.5"><rect width="1" height="1"/></g></svg>"##,
        r##"<svg viewBox="0 0 10 10"><defs><linearGradient id="a" x1="0" x2="1"><stop offset="0" stop-color="#f00"/><stop offset="1" stop-color="rgba(0,0,255,0.5)"/></linearGradient><radialGradient id="b" href="#a" cx="0.5" r="0.5"/></defs><rect width="10" height="10" fill="url(#b)"/></svg>"##,
        r##"<svg viewBox="0 0 10 10"><rect width="5" height="5" style="fill:#0f0;stroke:hsl(10,50%,50%);stroke-width:1.5px;opacity:.3"><animate attributeName="x" from="0" to="5" dur="1s" repeatCount="indefinite"/><animateTransform attributeName="transform" type="rotate" from="0 5 5" to="360 5 5" dur="2s"/></rect></svg>"##,
        "\u{feff}<!-- c --><svg><text x=\"1\">hi</text></svg>",
    ] {
        out.push(seed.as_bytes().to_vec());
    }
    for depth in [1, 100, 5000] {
        out.push(nested(depth));
    }
    // REGRESS (generated, as 10 KB does not belong in a list): 3450 `<g>` overflowed an 8 MiB stack.
    let mut deep = b"<svg viewB 10\">".to_vec();
    gen::chain(b"<g>", 3450, &mut deep);
    out.push(deep);
}

const NUMBERS: [&str; 14] = ["0", "1", "-1", "3.5", ".5", "-.5e2", "1e30", "1e-30", "1e999", "NaN", "inf", "999999999999", "1,2", "-0"];
const PATH_COMMANDS: &[u8] = b"MmLlHhVvCcSsQqTtAaZz";

fn number(rng: &mut Rng, out: &mut Vec<u8>) {
    out.extend_from_slice(NUMBERS[rng.below(NUMBERS.len())].as_bytes());
    out.push(b' ');
}

/// A document of one of four shapes: nested groups, long path data, a chain of transforms, or
/// gradients that refer to each other.
fn svg_generate(rng: &mut Rng, out: &mut Vec<u8>) {
    out.extend_from_slice(b"<svg viewBox=\"0 0 10 10\">");
    match rng.below(4) {
        0 => {
            let open: &[u8] = [&b"<g>"[..], b"<g transform=\"rotate(3)\">", b"<svg x=\"1\">", b"<a>"][rng.below(4)];
            let close: &[u8] = if open.starts_with(b"<svg") { b"</svg>" } else if open.starts_with(b"<a") { b"</a>" } else { b"</g>" };
            gen::nest(open, close, RECT, rng.below(200), out);
        }
        1 => {
            out.extend_from_slice(b"<path d=\"");
            for _ in 0..rng.below(64) {
                out.push(PATH_COMMANDS[rng.below(PATH_COMMANDS.len())]);
                for _ in 0..rng.below(8) {
                    number(rng, out);
                }
            }
            out.extend_from_slice(b"\"/>");
        }
        2 => {
            out.extend_from_slice(b"<g transform=\"");
            for _ in 0..rng.below(16) {
                out.extend_from_slice([&b"matrix("[..], b"translate(", b"scale(", b"rotate(", b"skewX(", b"skewY("][rng.below(6)]);
                for _ in 0..rng.below(7) {
                    number(rng, out);
                }
                out.extend_from_slice(b") ");
            }
            out.extend_from_slice(b"\">");
            out.extend_from_slice(RECT);
            out.extend_from_slice(b"</g>");
        }
        _ => {
            out.extend_from_slice(b"<defs>");
            let count = 1 + rng.below(8);
            for id in 0..count {
                let target = rng.below(count);
                out.extend_from_slice(format!("<linearGradient id=\"g{id}\" href=\"#g{target}\"><stop offset=\"").as_bytes());
                number(rng, out);
                out.extend_from_slice(b"\"/></linearGradient>");
            }
            out.extend_from_slice(b"</defs><rect width=\"1\" height=\"1\" fill=\"url(#g0)\"/>");
        }
    }
    out.extend_from_slice(b"</svg>");
}

const SVG_DICT: &[&[u8]] = &[
    b"<svg", b"</svg>", b"<g>", b"</g>", b"<path d=\"", b"<rect ", b"<circle ", b"<use href=\"#", b"<linearGradient id=\"", b"<radialGradient ", b"<stop offset=\"", b"<animate ",
    b"<animateTransform ", b"<defs>", b"<style>", b"<text>", b"transform=\"", b"matrix(", b"rotate(", b"viewBox=\"", b"width=\"", b"style=\"", b"url(#", b"href=\"#", b"1e999", b"NaN", b"-.5e-",
    b"<!--", b"<![CDATA[", b"&amp;", b"&#x", b"\"/>",
];

static SVG: Target = Target { name: "svg", run: run_svg, seeds: svg_seeds, dict: SVG_DICT, generate: Some(svg_generate), max_len: 64 << 10, smoke_execs: 1500, ..Target::BASE };

/// Inputs that once broke the target, each run first in smoke.
const REGRESS: &[(&str, &[u8])] = &[
    ("path data with a number after z ends the path", br#"<svg><path d="M0 0z1"/></svg>"#),
    ("path data with a lone sign ends the path", br#"<svg><path d="M0 0 -"/></svg>"#),
    ("a NUL in a gradient stop colour is read as U+FFFD; parse_hex sliced inside it", b"<svg><defs><linearGradient><stop stop-color=\"#0\x0000\">"),
    ("a NUL in a stroke colour is read as U+FFFD; parse_hex sliced inside it", b"<svg stroke=\"#00\x000\">"),
    ("a NUL in a style fill colour is read as U+FFFD; parse_hex sliced inside it", b"<svg style=fill:#0\x000000>"),
    ("two NULs in a stroke colour are read as U+FFFD; parse_hex sliced inside them", b"<svg stroke=\"#00\x00\x00\">"),
    ("a late NUL in a gradient stop colour is read as U+FFFD; parse_hex sliced inside it", b"<svg><defs><linearGradient><stop stop-color=\"#0000\x000\">"),
];

#[test]
fn fuzz_svg() {
    makepad_fuzz::run(&SVG, REGRESS);
}
