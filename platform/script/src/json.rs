use relax_api::relax_api;
use crate::heap::*;
use crate::makepad_live_id::live_id::*;
use crate::makepad_live_id::makepad_live_id_macros::*;
use crate::tokenizer::*;
use crate::value::*;

#[derive(Debug)]
pub(crate) enum State {
    Root,
    RootMaybeObject,
    ObjectKey(ScriptObject),
    ObjectColon(ScriptObject, ScriptValue),
    ObjectValue(ScriptObject, ScriptValue),
    Array(ScriptArray),
}

#[relax_api(handle, run)]
#[derive(Default)]
pub struct JsonParser {
    pub(crate) index: u32,
    pub root: ScriptValue,
    pub(crate) state: Vec<State>,
    pub errors: Vec<(u32, String)>,
    /// A `-` seen in value position, waiting for its number. The tokenizer
    /// emits the sign as its own Operator token, so without this every
    /// negative value (and, in an object, its whole key) was dropped.
    negate: bool,
}

impl JsonParser {
    pub fn clear(&mut self) {
        self.index = 0;
        self.root = NIL;
        self.state.clear();
        self.state.push(State::Root);
        self.errors.clear();
        self.negate = false;
    }

    /// Applies a pending `-` to a freshly-read number.
    fn signed(&mut self, v: f64) -> f64 {
        if self.negate {
            self.negate = false;
            return -v;
        }
        v
    }
}

impl JsonParser {
    fn parse_step(&mut self, tok: ScriptToken, heap: &mut ScriptHeap) {
        match self.state.pop().unwrap() {
            State::RootMaybeObject => {
                let key = self.root;
                let new_obj = heap.new_object();
                if heap.allocation_error_pending {
                    self.root = NIL;
                    return;
                }
                heap.set_string_keys(new_obj);
                self.root = new_obj.into();
                match tok {
                    ScriptToken::Operator(id) => match id {
                        id!(:) => {
                            self.state.push(State::ObjectValue(new_obj, key));
                        }
                        x => {
                            self.errors.push((
                                self.index,
                                format!("JsonParser: Unexpected token in json root {:?}", x),
                            ));
                        }
                    },
                    x => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected token in json root {:?}", x),
                        ));
                    }
                }
            }
            State::Root => {
                if let ScriptToken::Operator(op) = tok {
                    if op == id!(-) {
                        self.negate = true;
                        self.state.push(State::Root);
                        return;
                    }
                }
                match tok {
                    ScriptToken::Identifier(id) => match id {
                        id!(true) => self.root = TRUE.into(),
                        id!(false) => self.root = FALSE.into(),
                        id!(null) => self.root = NIL.into(),
                        x => {
                            self.root = ScriptValue::from_escaped_id(x);
                            self.state.push(State::RootMaybeObject)
                        }
                    },
                    ScriptToken::String(v) => {
                        self.root = v;
                        self.state.push(State::RootMaybeObject);
                    }
                    ScriptToken::U40(v) | ScriptToken::AbstractU64(v) => {
                        let n = self.signed(v as f64);
                        self.root = n.into();
                        self.state.push(State::RootMaybeObject);
                    }
                    ScriptToken::F64(v) => {
                        let n = self.signed(v);
                        self.root = n.into();
                        self.state.push(State::RootMaybeObject);
                    }
                    ScriptToken::Color(v) => {
                        self.root = v.into();
                        self.state.push(State::RootMaybeObject);
                    }
                    ScriptToken::OpenCurly => {
                        // object
                        let new_obj = heap.new_object();
                        if heap.allocation_error_pending {
                            self.root = NIL;
                            return;
                        }
                        heap.set_string_keys(new_obj);
                        self.root = new_obj.into();
                        self.state.push(State::ObjectKey(new_obj));
                    }
                    ScriptToken::OpenSquare => {
                        //
                        let new_arr = heap.new_array();
                        if heap.allocation_error_pending {
                            self.root = NIL;
                            return;
                        }
                        self.root = new_arr.into();
                        self.state.push(State::Array(new_arr));
                    }
                    ScriptToken::CloseSquare
                    | ScriptToken::CloseRound
                    | ScriptToken::CloseCurly => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected ] or }} or ) in json root"),
                        ));
                    }
                    x => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected token in json root {:?}", x),
                        ));
                    }
                }
            }
            State::ObjectKey(obj) => {
                // we require a string or identifier
                match tok {
                    ScriptToken::Identifier(id) => {
                        self.state.push(State::ObjectColon(obj, id.into()));
                    }
                    ScriptToken::String(v) => {
                        self.state.push(State::ObjectColon(obj, v.into()));
                    }
                    ScriptToken::F64(v) => {
                        self.state.push(State::ObjectColon(obj, v.into()));
                    }
                    ScriptToken::Color(v) => {
                        self.state.push(State::ObjectColon(obj, v.into()));
                    }
                    // nonstandard, allow objects and arrays as keys
                    ScriptToken::OpenCurly => {
                        // object
                        let new_obj = heap.new_object();
                        if heap.allocation_error_pending {
                            return;
                        }
                        heap.set_string_keys(new_obj);
                        self.state.push(State::ObjectColon(obj, new_obj.into()));
                        self.state.push(State::ObjectKey(new_obj));
                    }
                    ScriptToken::OpenSquare => {
                        //
                        let new_arr = heap.new_array();
                        if heap.allocation_error_pending {
                            return;
                        }
                        self.state.push(State::ObjectColon(obj, new_arr.into()));
                        self.state.push(State::Array(new_arr));
                    }
                    ScriptToken::CloseCurly => {}
                    ScriptToken::CloseRound | ScriptToken::CloseSquare => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected ] or ) in object"),
                        ));
                    }
                    ScriptToken::Operator(id) => {
                        self.state.push(State::ObjectKey(obj));
                        match id {
                            id!(,) => {}
                            x => {
                                self.errors.push((
                                    self.index,
                                    format!("JsonParser: Unexpected operator in object {}", x),
                                ));
                            }
                        }
                    }
                    x => {
                        self.state.push(State::ObjectKey(obj));
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected token in object {:?}", x),
                        ));
                    }
                }
            }
            State::ObjectColon(obj, key) => match tok {
                ScriptToken::Operator(id) => match id {
                    id!(:) => {
                        self.state.push(State::ObjectValue(obj, key));
                    }
                    x => {
                        self.state.push(State::ObjectKey(obj));
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected operator expecting ':' {}", x),
                        ));
                    }
                },
                x => {
                    self.state.push(State::ObjectKey(obj));
                    self.errors.push((
                        self.index,
                        format!(
                            "JsonParser: Unexpected token waiting for object ':' {:?}",
                            x
                        ),
                    ));
                }
            },
            State::ObjectValue(obj, key) => {
                // A leading `-` is its own token; keep waiting for the number
                // it belongs to instead of consuming the value slot.
                if let ScriptToken::Operator(op) = tok {
                    if op == id!(-) {
                        self.negate = true;
                        self.state.push(State::ObjectValue(obj, key));
                        return;
                    }
                }
                self.state.push(State::ObjectKey(obj));
                match tok {
                    ScriptToken::Identifier(id) => match id {
                        id!(true) => heap.set_value_def(obj, key, TRUE),
                        id!(false) => heap.set_value_def(obj, key, FALSE),
                        id!(null) => heap.set_value_def(obj, key, NIL),
                        x => heap.set_value_def(obj, key, x.into()),
                    },
                    ScriptToken::String(v) => {
                        heap.set_value_def(obj, key, v);
                    }
                    ScriptToken::U40(v) | ScriptToken::AbstractU64(v) => {
                        let n = self.signed(v as f64);
                        heap.set_value_def(obj, key, n.into());
                    }
                    ScriptToken::F64(v) => {
                        let n = self.signed(v);
                        heap.set_value_def(obj, key, n.into());
                    }
                    ScriptToken::Color(v) => {
                        heap.set_value_def(obj, key, v.into());
                    }
                    ScriptToken::OpenCurly => {
                        // object
                        let new_obj = heap.new_object();
                        if heap.allocation_error_pending {
                            return;
                        }
                        heap.set_string_keys(new_obj);
                        heap.set_value_def(obj, key, new_obj.into());
                        self.state.push(State::ObjectKey(new_obj));
                    }
                    ScriptToken::OpenSquare => {
                        //
                        let new_arr = heap.new_array();
                        if heap.allocation_error_pending {
                            return;
                        }
                        heap.set_value_def(obj, key, new_arr.into());
                        self.state.push(State::Array(new_arr));
                    }
                    ScriptToken::CloseCurly => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected }} expecting object value"),
                        ));
                        self.state.pop();
                        // end of array
                    }
                    ScriptToken::CloseRound | ScriptToken::CloseSquare => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected ] or ) in array"),
                        ));
                    }
                    ScriptToken::Operator(op) => {
                        if op != id!(,) {
                            self.errors.push((
                                self.index,
                                format!("JsonParser: Unexpected operator expecting ',' {}", op),
                            ));
                        }
                    }
                    x => {
                        self.errors
                            .push((self.index, format!("JsonParser: Unexpected token {:?}", x)));
                    }
                }
            }
            State::Array(arr) => {
                if let ScriptToken::Operator(op) = tok {
                    if op == id!(-) {
                        self.negate = true;
                        self.state.push(State::Array(arr));
                        return;
                    }
                }
                self.state.push(State::Array(arr));
                // alright we can parse a value or ]
                match tok {
                    ScriptToken::Identifier(id) => match id {
                        id!(true) => heap.array_push_unchecked(arr, TRUE),
                        id!(false) => heap.array_push_unchecked(arr, FALSE),
                        id!(null) => heap.array_push_unchecked(arr, NIL),
                        x => heap.array_push_unchecked(arr, x.into()),
                    },
                    ScriptToken::String(v) => {
                        heap.array_push_unchecked(arr, v);
                    }
                    ScriptToken::U40(v) | ScriptToken::AbstractU64(v) => {
                        let n = self.signed(v as f64);
                        heap.array_push_unchecked(arr, n.into());
                    }
                    ScriptToken::F64(v) => {
                        let n = self.signed(v);
                        heap.array_push_unchecked(arr, n.into());
                    }
                    ScriptToken::Color(v) => {
                        heap.array_push_unchecked(arr, ScriptValue::from_color(v));
                    }
                    ScriptToken::OpenCurly => {
                        // object
                        let new_obj = heap.new_object();
                        if heap.allocation_error_pending {
                            return;
                        }
                        heap.set_string_keys(new_obj);
                        heap.array_push_unchecked(arr, new_obj.into());
                        self.state.push(State::ObjectKey(new_obj));
                    }
                    ScriptToken::OpenSquare => {
                        //
                        let new_arr = heap.new_array();
                        if heap.allocation_error_pending {
                            return;
                        }
                        heap.array_push_unchecked(arr, new_arr.into());
                        self.state.push(State::Array(new_arr));
                    }
                    ScriptToken::CloseSquare => {
                        // end of array
                        self.state.pop();
                    }
                    ScriptToken::CloseRound | ScriptToken::CloseCurly => {
                        self.errors.push((
                            self.index,
                            format!("JsonParser: Unexpected }} or ) in array"),
                        ));
                    }
                    ScriptToken::Operator(op) => {
                        if op != id!(,) {
                            self.errors.push((
                                self.index,
                                format!("JsonParser: Unexpected operator expecting ',' {}", op),
                            ));
                        }
                    }
                    x => {
                        self.errors
                            .push((self.index, format!("JsonParser: Unexpected token {:?}", x)));
                    }
                }
            }
        }
    }

    pub fn parse(&mut self, tokens: &[ScriptTokenPos], heap: &mut ScriptHeap) {
        while self.index < tokens.len() as u32 && !self.state.is_empty() && !heap.allocation_error_pending {
            let tok = if let Some(tok) = tokens.get(self.index as usize) {
                tok.token.clone()
            } else {
                ScriptToken::StreamEnd
            };
            self.parse_step(tok, heap);
            self.index += 1;
        }
        if heap.allocation_error_pending {
            self.root = NIL;
        }
    }
}

#[relax_api(handle, default, run)]
#[derive(Default)]
pub struct JsonParserThread {
    pub tokenizer: ScriptTokenizer,
    pub parser: JsonParser,
}

#[relax_api(run)]
impl JsonParserThread {
    #[relax_api(run)]
    pub fn read_json(&mut self, json: &str, heap: &mut ScriptHeap) -> ScriptValue {
        self.tokenizer.clear();
        self.parser.clear();
        self.tokenizer.tokenize(json, heap);
        if heap.allocation_error_pending { return NIL; }
        self.tokenizer.finish(heap);
        if heap.allocation_error_pending { return NIL; }
        self.parser.parse(&self.tokenizer.tokens, heap);
        if heap.allocation_error_pending { return NIL; }
        return self.parser.root;
    }
}
