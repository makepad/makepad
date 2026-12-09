//! State machine transitions for [`super::Tokenizer`] (WHATWG HTML §13.2.5).

use super::{is_ws, Doctype, Raw, State, Tokenizer};

impl Tokenizer {
    /// Runs one state on one input character. Returns `false` when it has to
    /// wait for more input.
    pub(super) fn step(&mut self) -> bool {
        use State as S;
        if self.state == S::MarkupDeclarationOpen {
            return self.markup_declaration_open();
        }
        let c: Option<char> = if self.pos < self.end() {
            let c = self.input[self.pos];
            self.pos += 1;
            Some(c)
        } else if self.closed() {
            None
        } else {
            return false;
        };
        // Puts the character back and continues in another state.
        macro_rules! reconsume {
            ($state:expr) => {{
                if c.is_some() {
                    self.pos -= 1;
                }
                self.state = $state;
            }};
        }
        match self.state {
            S::Data => match c {
                Some('&') => return self.char_ref_in_text(),
                Some('<') => self.state = S::TagOpen,
                Some(c) => self.emit_text(c, |c| matches!(c, '&' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::Rcdata => match c {
                Some('&') => return self.char_ref_in_text(),
                Some('<') => self.state = S::RawLessThan(Raw::Rcdata),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '&' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::Rawtext => match c {
                Some('<') => self.state = S::RawLessThan(Raw::Rawtext),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '<' | '\0')),
                None => self.emit_eof(),
            },
            S::ScriptData => match c {
                Some('<') => self.state = S::RawLessThan(Raw::ScriptData),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '<' | '\0')),
                None => self.emit_eof(),
            },
            S::Plaintext => match c {
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| c == '\0'),
                None => self.emit_eof(),
            },
            S::TagOpen => match c {
                Some('!') => self.state = S::MarkupDeclarationOpen,
                Some('/') => self.state = S::EndTagOpen,
                Some(c) if c.is_ascii_alphabetic() => {
                    self.start_tag(false);
                    reconsume!(S::TagName);
                }
                Some('?') => {
                    self.comment.clear();
                    reconsume!(S::BogusComment);
                }
                None => {
                    self.emit_char('<');
                    self.emit_eof();
                }
                Some(_) => {
                    self.emit_char('<');
                    reconsume!(S::Data);
                }
            },
            S::EndTagOpen => match c {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.start_tag(true);
                    reconsume!(S::TagName);
                }
                Some('>') => self.state = S::Data,
                None => {
                    self.emit_str("</");
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.clear();
                    reconsume!(S::BogusComment);
                }
            },
            S::TagName => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeAttributeName,
                Some('/') => self.state = S::SelfClosingStartTag,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                Some('\0') => self.tag.name.push('\u{FFFD}'),
                Some(c) => self.tag.name.push(c.to_ascii_lowercase()),
                None => self.emit_eof(),
            },
            S::RawLessThan(raw) => match (raw, c) {
                (_, Some('/')) => {
                    self.temp.clear();
                    self.state = S::RawEndTagOpen(raw);
                }
                (Raw::ScriptData, Some('!')) => {
                    self.state = S::ScriptDataEscapeStart;
                    self.emit_str("<!");
                }
                (Raw::ScriptDataEscaped, Some(ch)) if ch.is_ascii_alphabetic() => {
                    self.temp.clear();
                    self.emit_char('<');
                    reconsume!(S::ScriptDataDoubleEscapeStart);
                }
                _ => {
                    self.emit_char('<');
                    reconsume!(Self::raw_state(raw));
                }
            },
            S::RawEndTagOpen(raw) => match c {
                Some(ch) if ch.is_ascii_alphabetic() => {
                    self.start_tag(true);
                    reconsume!(S::RawEndTagName(raw));
                }
                _ => {
                    self.emit_str("</");
                    reconsume!(Self::raw_state(raw));
                }
            },
            S::RawEndTagName(raw) => {
                let appropriate = self.appropriate_end_tag();
                match c {
                    Some(ch) if is_ws(ch) && appropriate => self.state = S::BeforeAttributeName,
                    Some('/') if appropriate => self.state = S::SelfClosingStartTag,
                    Some('>') if appropriate => {
                        self.state = S::Data;
                        self.emit_tag();
                    }
                    Some(ch) if ch.is_ascii_alphabetic() => {
                        self.tag.name.push(ch.to_ascii_lowercase());
                        self.temp.push(ch);
                    }
                    _ => {
                        self.emit_str("</");
                        let temp = std::mem::take(&mut self.temp);
                        self.emit_str(&temp);
                        reconsume!(Self::raw_state(raw));
                    }
                }
            }
            S::ScriptDataEscapeStart => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapeStartDash;
                    self.emit_char('-');
                }
                _ => reconsume!(S::ScriptData),
            },
            S::ScriptDataEscapeStartDash => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                _ => reconsume!(S::ScriptData),
            },
            S::ScriptDataEscaped => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapedDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = S::RawLessThan(Raw::ScriptDataEscaped),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '-' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::ScriptDataEscapedDash => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = S::RawLessThan(Raw::ScriptDataEscaped),
                Some('\0') => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataEscapedDashDash => match c {
                Some('-') => self.emit_char('-'),
                Some('<') => self.state = S::RawLessThan(Raw::ScriptDataEscaped),
                Some('>') => {
                    self.state = S::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapeStart | S::ScriptDataDoubleEscapeEnd => {
                let start = self.state == S::ScriptDataDoubleEscapeStart;
                match c {
                    Some(ch) if is_ws(ch) || ch == '/' || ch == '>' => {
                        let script = self.temp == "script";
                        self.state = if script == start {
                            S::ScriptDataDoubleEscaped
                        } else {
                            S::ScriptDataEscaped
                        };
                        self.emit_char(ch);
                    }
                    Some(ch) if ch.is_ascii_alphabetic() => {
                        self.temp.push(ch.to_ascii_lowercase());
                        self.emit_char(ch);
                    }
                    _ => {
                        if start {
                            reconsume!(S::ScriptDataEscaped);
                        } else {
                            reconsume!(S::ScriptDataDoubleEscaped);
                        }
                    }
                }
            }
            S::ScriptDataDoubleEscaped => match c {
                Some('-') => {
                    self.state = S::ScriptDataDoubleEscapedDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = S::ScriptDataDoubleEscapedLessThan;
                    self.emit_char('<');
                }
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '-' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapedDash => match c {
                Some('-') => {
                    self.state = S::ScriptDataDoubleEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = S::ScriptDataDoubleEscapedLessThan;
                    self.emit_char('<');
                }
                Some('\0') => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapedDashDash => match c {
                Some('-') => self.emit_char('-'),
                Some('<') => {
                    self.state = S::ScriptDataDoubleEscapedLessThan;
                    self.emit_char('<');
                }
                Some('>') => {
                    self.state = S::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapedLessThan => match c {
                Some('/') => {
                    self.temp.clear();
                    self.state = S::ScriptDataDoubleEscapeEnd;
                    self.emit_char('/');
                }
                _ => reconsume!(S::ScriptDataDoubleEscaped),
            },
            S::BeforeAttributeName => match c {
                Some(c) if is_ws(c) => {}
                Some('/') | Some('>') | None => reconsume!(S::AfterAttributeName),
                Some('=') => {
                    self.start_attr();
                    self.attr_name_push('=');
                    self.state = S::AttributeName;
                }
                Some(_) => {
                    self.start_attr();
                    reconsume!(S::AttributeName);
                }
            },
            S::AttributeName => match c {
                Some('/') | Some('>') | None => reconsume!(S::AfterAttributeName),
                Some(c) if is_ws(c) => reconsume!(S::AfterAttributeName),
                Some('=') => self.state = S::BeforeAttributeValue,
                Some('\0') => self.attr_name_push('\u{FFFD}'),
                Some(c) => self.attr_name_push(c.to_ascii_lowercase()),
            },
            S::AfterAttributeName => match c {
                Some(c) if is_ws(c) => {}
                Some('/') => self.state = S::SelfClosingStartTag,
                Some('=') => self.state = S::BeforeAttributeValue,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.start_attr();
                    reconsume!(S::AttributeName);
                }
            },
            S::BeforeAttributeValue => match c {
                Some(c) if is_ws(c) => {}
                Some('"') => self.state = S::AttributeValueDouble,
                Some('\'') => self.state = S::AttributeValueSingle,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                _ => reconsume!(S::AttributeValueUnquoted),
            },
            S::AttributeValueDouble | S::AttributeValueSingle => {
                let quote = if self.state == S::AttributeValueDouble { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = S::AfterAttributeValueQuoted,
                    Some('&') => return self.char_ref_in_attr(),
                    Some('\0') => self.attr_value_push('\u{FFFD}'),
                    Some(c) => self.attr_value_push(c),
                    None => self.emit_eof(),
                }
            }
            S::AttributeValueUnquoted => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeAttributeName,
                Some('&') => return self.char_ref_in_attr(),
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                Some('\0') => self.attr_value_push('\u{FFFD}'),
                Some(c) => self.attr_value_push(c),
                None => self.emit_eof(),
            },
            S::AfterAttributeValueQuoted => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeAttributeName,
                Some('/') => self.state = S::SelfClosingStartTag,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => reconsume!(S::BeforeAttributeName),
            },
            S::SelfClosingStartTag => match c {
                Some('>') => {
                    self.tag.self_closing = true;
                    self.state = S::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => reconsume!(S::BeforeAttributeName),
            },
            S::BogusComment => match c {
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some('\0') => self.comment.push('\u{FFFD}'),
                Some(c) => self.comment.push(c),
            },
            S::MarkupDeclarationOpen => {}
            S::CommentStart => match c {
                Some('-') => self.state = S::CommentStartDash,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                _ => reconsume!(S::Comment),
            },
            S::CommentStartDash => match c {
                Some('-') => self.state = S::CommentEnd,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    reconsume!(S::Comment);
                }
            },
            S::Comment => match c {
                Some('<') => {
                    self.comment.push('<');
                    self.state = S::CommentLessThan;
                }
                Some('-') => self.state = S::CommentEndDash,
                Some('\0') => self.comment.push('\u{FFFD}'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(c) => self.comment.push(c),
            },
            S::CommentLessThan => match c {
                Some('!') => {
                    self.comment.push('!');
                    self.state = S::CommentLessThanBang;
                }
                Some('<') => self.comment.push('<'),
                _ => reconsume!(S::Comment),
            },
            S::CommentLessThanBang => match c {
                Some('-') => self.state = S::CommentLessThanBangDash,
                _ => reconsume!(S::Comment),
            },
            S::CommentLessThanBangDash => match c {
                Some('-') => self.state = S::CommentLessThanBangDashDash,
                _ => reconsume!(S::CommentEndDash),
            },
            S::CommentLessThanBangDashDash => reconsume!(S::CommentEnd),
            S::CommentEndDash => match c {
                Some('-') => self.state = S::CommentEnd,
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    reconsume!(S::Comment);
                }
            },
            S::CommentEnd => match c {
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                Some('!') => self.state = S::CommentEndBang,
                Some('-') => self.comment.push('-'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--");
                    reconsume!(S::Comment);
                }
            },
            S::CommentEndBang => match c {
                Some('-') => {
                    self.comment.push_str("--!");
                    self.state = S::CommentEndDash;
                }
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--!");
                    reconsume!(S::Comment);
                }
            },
            S::Doctype => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeDoctypeName,
                None => {
                    self.doctype = Doctype { force_quirks: true, ..Doctype::default() };
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => reconsume!(S::BeforeDoctypeName),
            },
            S::BeforeDoctypeName => match c {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.doctype = Doctype { force_quirks: true, ..Doctype::default() };
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => {
                    self.doctype = Doctype { force_quirks: true, ..Doctype::default() };
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(c) => {
                    let c = if c == '\0' { '\u{FFFD}' } else { c.to_ascii_lowercase() };
                    self.doctype = Doctype { name: Some(c.to_string()), ..Doctype::default() };
                    self.state = S::DoctypeName;
                }
            },
            S::DoctypeName => match c {
                Some(c) if is_ws(c) => self.state = S::AfterDoctypeName,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(c) => {
                    let c = if c == '\0' { '\u{FFFD}' } else { c.to_ascii_lowercase() };
                    self.doctype.name.get_or_insert_with(String::new).push(c);
                }
            },
            S::AfterDoctypeName => match c {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => {
                    // The keyword starts at the character just consumed.
                    self.pos -= 1;
                    let public = self.lookahead("PUBLIC", true);
                    let system = self.lookahead("SYSTEM", true);
                    if public == Some(true) {
                        self.pos += 6;
                        self.state = S::AfterDoctypePublicKeyword;
                    } else if system == Some(true) {
                        self.pos += 6;
                        self.state = S::AfterDoctypeSystemKeyword;
                    } else if public.is_none() || system.is_none() {
                        return false;
                    } else {
                        self.doctype.force_quirks = true;
                        self.state = S::BogusDoctype;
                    }
                }
            },
            S::AfterDoctypePublicKeyword | S::BeforeDoctypePublicId => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeDoctypePublicId,
                Some('"') => {
                    self.doctype.public_id = Some(String::new());
                    self.state = S::DoctypePublicIdDouble;
                }
                Some('\'') => {
                    self.doctype.public_id = Some(String::new());
                    self.state = S::DoctypePublicIdSingle;
                }
                Some('>') => self.doctype_abrupt_end(),
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    reconsume!(S::BogusDoctype);
                }
            },
            S::DoctypePublicIdDouble | S::DoctypePublicIdSingle => {
                let quote = if self.state == S::DoctypePublicIdDouble { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = S::AfterDoctypePublicId,
                    Some('>') => self.doctype_abrupt_end(),
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c };
                        self.doctype.public_id.get_or_insert_with(String::new).push(c);
                    }
                }
            }
            S::AfterDoctypePublicId | S::BetweenDoctypePublicAndSystem => match c {
                Some(c) if is_ws(c) => self.state = S::BetweenDoctypePublicAndSystem,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                Some('"') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdDouble;
                }
                Some('\'') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdSingle;
                }
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    reconsume!(S::BogusDoctype);
                }
            },
            S::AfterDoctypeSystemKeyword | S::BeforeDoctypeSystemId => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeDoctypeSystemId,
                Some('"') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdDouble;
                }
                Some('\'') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdSingle;
                }
                Some('>') => self.doctype_abrupt_end(),
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    reconsume!(S::BogusDoctype);
                }
            },
            S::DoctypeSystemIdDouble | S::DoctypeSystemIdSingle => {
                let quote = if self.state == S::DoctypeSystemIdDouble { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = S::AfterDoctypeSystemId,
                    Some('>') => self.doctype_abrupt_end(),
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c };
                        self.doctype.system_id.get_or_insert_with(String::new).push(c);
                    }
                }
            }
            S::AfterDoctypeSystemId => match c {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => reconsume!(S::BogusDoctype),
            },
            S::BogusDoctype => match c {
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => {}
            },
            S::CdataSection => match c {
                Some(']') => self.state = S::CdataSectionBracket,
                Some(c) => self.emit_char(c),
                None => self.emit_eof(),
            },
            S::CdataSectionBracket => match c {
                Some(']') => self.state = S::CdataSectionEnd,
                _ => {
                    self.emit_char(']');
                    reconsume!(S::CdataSection);
                }
            },
            S::CdataSectionEnd => match c {
                Some(']') => self.emit_char(']'),
                Some('>') => self.state = S::Data,
                _ => {
                    self.emit_str("]]");
                    reconsume!(S::CdataSection);
                }
            },
        }
        true
    }

    /// The input ended inside a DOCTYPE.
    fn doctype_eof(&mut self) {
        self.doctype.force_quirks = true;
        self.emit_doctype();
        self.emit_eof();
    }

    /// A `>` cut a DOCTYPE short.
    fn doctype_abrupt_end(&mut self) {
        self.doctype.force_quirks = true;
        self.state = State::Data;
        self.emit_doctype();
    }
}
