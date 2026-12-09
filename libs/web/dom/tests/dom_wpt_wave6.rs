//! Wave 6 DOM conformance tests: XML 1.0 Fifth Edition `Name` production and
//! WHATWG DOM §4.9 `Document.createProcessingInstruction(target, data)` validation.

#![forbid(unsafe_code)]

use makepad_web_dom::{is_valid_processing_instruction, is_valid_xml_name};

#[test]
fn w6_wpt_processing_instruction_xml_name_vectors() {
    // Official WPT dom/nodes/Document-createProcessingInstruction.js invalid vectors:
    let invalid = [
        ("A", "?>"),
        ("", "x"),
        ("-A", "x"),
        (".A", "x"),
        ("0A", "x"),
        (" A", "x"),
        ("\tA", "x"),
        ("A B", "x"),
        ("A\tB", "x"),
        ("\u{00AA}", "x"),
        ("A\u{00AA}", "x"),
        ("\u{00BA}", "x"),
        ("A\u{00BA}", "x"),
        ("\u{00B7}A", "x"),
        ("\u{00D7}A", "x"),
        ("A\u{00D7}", "x"),
        ("\u{00F7}A", "x"),
        ("A\u{00F7}", "x"),
        ("\u{037E}", "x"),
        ("\u{2000}", "x"),
        ("\u{FFFE}", "x"),
        ("\u{FFFF}", "x"),
        ("\u{F0000}", "x"),
        ("\u{10FFFF}", "x"),
        ("\\A", "x"),
        ("\x0c", "x"),
        ("0", "x"),
    ];
    for (target, data) in invalid {
        assert!(
            !is_valid_processing_instruction(target, data),
            "expected invalid PI ({target:?}, {data:?})"
        );
    }

    // Official WPT dom/nodes/Document-createProcessingInstruction.js valid vectors:
    let valid = [
        ("xml:fail", "x"),
        (":", "x"),
        ("_0", "x"),
        ("A-B", "x"),
        ("A.B", "x"),
        ("A\u{00B7}A", "x"),
        ("A\u{0300}", "x"),
        ("A\u{203F}", "x"),
        ("a0", "x"),
        ("\u{02B3}A", "x"),
        ("\u{0591}A.B", "x"),
        ("\u{093F}A", "x"),
        ("\u{20E3}A", "x"),
        ("A\u{2166}", "x"),
        ("\u{F900}", "x"),
        ("\u{FFFD}", "x"),
        ("\u{10000}", "x"),
        ("\u{1F600}", "x"),
        ("\u{EFFFF}", "x"),
    ];
    for (target, data) in valid {
        assert!(is_valid_xml_name(target), "expected valid XML Name {target:?}");
        assert!(
            is_valid_processing_instruction(target, data),
            "expected valid PI ({target:?}, {data:?})"
        );
    }
}
