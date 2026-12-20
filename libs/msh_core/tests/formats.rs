#![forbid(unsafe_code)]

use makepad_msh_core::{BlockId, MshValue as Value, RowId, RunId, formats::{from, to}};

const RUN: RunId = RunId { block: BlockId { session: 1, serial: 2 }, gen: 1 };

#[test]
fn json_rows_align_by_key_and_retain_import_order() {
    let source = br#"[{"name":"a","size":20},{"size":10,"name":"b"}]"#;
    let value = from("json", source, RUN).unwrap();
    let Value::Table(table) = &value else { panic!("expected table") };
    assert_eq!(table.columns, ["name", "size"]);
    assert_eq!(table.rows[1].id, RowId { origin: RUN, ordinal: 1 });
    assert_eq!(table.rows[1].values, [Value::text("b"), Value::I64(10)]);
    assert_eq!(to("csv", &value).unwrap(), b"name,size\na,20\nb,10\n");
    assert_eq!(to("text", &value).unwrap(), b"name\tsize\na\t20\nb\t10\n");
    assert_eq!(from("json", &to("json", &value).unwrap(), RUN).unwrap(), value);
}

#[test]
fn json_preserves_sparse_and_nested_data_and_refuses_duplicate_keys() {
    let source = br#"[{"a":[null,true,1.5]},{"b":"line\n\u0001"}]"#;
    let value = from("json", source, RUN).unwrap();
    assert!(matches!(value, Value::List(_)));
    assert_eq!(to("json", &value).unwrap(), source);
    assert!(from("json", br#"{"a":1,"a":2}"#, RUN).is_err());
    assert!(to("json", &Value::F64(f64::INFINITY)).is_err());
}

#[test]
fn csv_preserves_quoted_scalars_crlf_and_unicode() {
    let source = "name,n,code,extra\r\n\"ä,\"\"b\"\"\r\nc\",1.25,0007,\r\nx,\"42\",false,\"\"";
    let value = from("csv", source.as_bytes(), RUN).unwrap();
    let Value::Table(table) = &value else { panic!("expected table") };
    assert_eq!(table.rows[0].values, [
        Value::text("ä,\"b\"\r\nc"), Value::F64(1.25), Value::text("0007"), Value::Null,
    ]);
    assert_eq!(table.rows[1].values, [
        Value::text("x"), Value::text("42"), Value::Bool(false), Value::text(""),
    ]);
    assert_eq!(from("csv", &to("csv", &value).unwrap(), RUN).unwrap(), value);
    for malformed in ["a,a\nx,y", "a,b\nx", "a\n\"oops", "a\nfoo\"bar", "a\n\"x\"y"] {
        assert!(from("csv", malformed.as_bytes(), RUN).is_err());
    }
}

#[test]
fn toml_preserves_integer_precision_and_structures() {
    let value = from("toml", br#"
title = "first\nsecond"
id = 9_007_199_254_740_993
code = 0xff
[settings]
active = true
levels = [1, 2.5]
[[items]]
label = "a"
[[items]]
label = "b"
"#, RUN).unwrap();
    assert_eq!(value.field("id").unwrap(), Value::I64(9_007_199_254_740_993));
    assert_eq!(value.field("code").unwrap(), Value::I64(255));
    assert_eq!(from("toml", &to("toml", &value).unwrap(), RUN).unwrap(), value);
    assert!(from("toml", b"a=1\na=2", RUN).is_err());
    assert!(to("toml", &from("json", br#"{"a":null}"#, RUN).unwrap()).is_err());
}

#[test]
fn toml_limits_structural_recursion_only() {
    let opens = "[".repeat(256);
    let quoted = format!("text = \"\"\"{opens}\"\"\" # {opens}\nempty = ''\n");
    let value = from("toml", quoted.as_bytes(), RUN).unwrap();
    assert_eq!(value.field("text").unwrap(), Value::text(opens.as_str()));
    let array = format!("a = {opens}1{}", "]".repeat(256));
    let dotted = format!("{}a = 1", "x.".repeat(256));
    for deep in [array, dotted] {
        assert!(from("toml", deep.as_bytes(), RUN).unwrap_err().contains("stack budget"));
    }
}

#[test]
fn text_is_exact_and_invalid_utf8_is_reported() {
    let source = "a\r\nβ".as_bytes();
    assert_eq!(to("text", &from("text", source, RUN).unwrap()).unwrap(), source);
    for format in ["json", "csv", "toml", "text"] {
        assert!(from(format, b"a\xff", RUN).unwrap_err().contains("index 1"));
    }
}
