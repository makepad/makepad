//! Gemma 4 between the hub's wire and the model.
//!
//! Clients speak one format whatever model answers: the tools block of
//! [`crate::local_llm::system_text`] or a `tools` row, `<tool_call>` markup and
//! `<tool_response>` turns, `<think>` around reasoning. Gemma 4 has its own
//! turns, tool declarations and calls, so requests become a [`Gemma4Chat`] here,
//! and replies become the common markup again.
//!
//! A reply is markup when its prompt declares tools, holds calls or asks for
//! reasoning ([`is_framed`]). Tags its text only quotes then carry an escape
//! ([`escape_markup`]), which the hub's readers take off. Any other reply is
//! plain text, exactly as the model wrote it.
//!
//! A rendered prompt travels as text: [`LlamaVocab::prompt_text`] of its
//! tokens, in which only the template's own markers read as markers.
use crate::local_llm::bare_calls::{self, Piece};
use crate::local_llm::{
    check_call_name, contract_calls, escape_markup, holdback_len, parse_tool_call, split_system_text, tool_call_markup, unescape_markup,
};
use crate::protocol::{ChatFormat, Gemma4Conversation, Gemma4Row, GEMMA4_CONVERSATION, GEMMA4_IMAGE_OPEN, TOOL_NOTE};
use makepad_ai_llm::{
    Gemma4Chat, Gemma4Message, Gemma4Part, Gemma4Reply, Gemma4Span, Gemma4Tokenizer, Gemma4Tool, Gemma4ToolCall,
    Gemma4Value, LlamaSession, LlamaSessionState, LlamaVocab,
};
use makepad_micro_serde::DeJson;
use makepad_strict_json::{parse, Value};

const TURN_END: &str = "<turn|>\n";
const USER_OPEN: &str = "<|turn>user\n";
const MODEL_OPEN: &str = "<|turn>model\n";
/// Ends a prompt whose reply starts inside a thought.
const THOUGHT_OPEN: &str = "<|channel>thought\n";
const RESPONSE_END: &str = "<tool_response|>";
/// Starts the refusal of a conversation whose calls and results do not pair.
pub(crate) const UNPAIRED: &str = "tool calls and results do not pair:";
/// Starts the refusal of a tools block without one tool that reads.
pub(crate) const UNREADABLE_TOOLS: &str = "no tool declaration reads as JSON:";

type Call = (String, Vec<(String, String)>);

/// How a worker empties its session between conversations.
///
/// `LlamaSession::reset` writes zeros over the whole KV cache, tens of
/// gigabytes at Gemma 4's window and seconds per prompt. Its layers keep no
/// recurrent state and mask every row past the current token, so going back to
/// the state before the first token is enough.
pub(crate) struct EmptySession(Option<LlamaSessionState>);

impl EmptySession {
    /// `session` must not hold any tokens yet.
    pub(crate) fn of(session: &LlamaSession) -> Result<Self, String> {
        debug_assert_eq!(session.token_count(), 0);
        let gemma4 = session.vocab().gemma4().is_some();
        let state = gemma4.then(|| session.save_state()).transpose();
        state.map(Self).map_err(|e| format!("save the empty session: {e:?}"))
    }

    pub(crate) fn restore(&self, session: &mut LlamaSession) -> makepad_ai_llm::Result<()> {
        match &self.0 {
            Some(state) => session.restore_state(state),
            None => session.reset(),
        }
    }
}

fn tokenizer(vocab: &LlamaVocab) -> Result<&Gemma4Tokenizer, String> {
    vocab.gemma4().ok_or_else(|| "this model does not carry a Gemma 4 tokenizer".to_string())
}

// ---- Prompts ----

/// The prompt a job's text stands for. Text that is not a conversation is the
/// caller's own prompt and stays as it is.
pub(crate) fn prompt_text(vocab: &LlamaVocab, prompt: &str) -> Result<String, String> {
    let Some(json) = prompt.strip_prefix(GEMMA4_CONVERSATION) else { return Ok(prompt.to_string()) };
    let conversation =
        Gemma4Conversation::deserialize_json(json).map_err(|e| format!("gemma4 conversation: {e:?}"))?;
    let (chat, pictures) = chat(&conversation)?;
    write(vocab, &chat, &pictures)
}

fn write(vocab: &LlamaVocab, chat: &Gemma4Chat, pictures: &[String]) -> Result<String, String> {
    let tokenizer = tokenizer(vocab)?;
    let mut out = String::new();
    for span in chat.render(tokenizer).map_err(|e| format!("gemma4 prompt: {e}"))? {
        match span {
            // The tokenizer adds the BOS of a cold prompt.
            Gemma4Span::Tokens(ids) => {
                let ids = ids.strip_prefix(&[tokenizer.bos]).unwrap_or(&ids);
                out.push_str(&vocab.prompt_text(ids).map_err(|e| format!("gemma4 prompt: {e}"))?);
            }
            Gemma4Span::Image(index) => {
                // The text on either side holds the picture's outer markers.
                out.push_str(GEMMA4_IMAGE_OPEN.strip_prefix("<|image>").unwrap_or_default());
                out.push_str(&pictures[index]);
            }
        }
    }
    // After a result the E4B ends its turn without a word unless it may think.
    if out.ends_with(RESPONSE_END) && !closes_empty_thoughts(tokenizer)? {
        out.push_str(THOUGHT_OPEN);
    }
    Ok(out)
}

/// Whether the model's template tells it not to think with an empty thought.
/// Such a model answers after a tool result without help.
fn closes_empty_thoughts(tokenizer: &Gemma4Tokenizer) -> Result<bool, String> {
    let spans = Gemma4Chat::default().render(tokenizer).map_err(|e| format!("gemma4 prompt: {e}"))?;
    let close = tokenizer.marker("<channel|>").map_err(|e| e.to_string())?;
    Ok(matches!(spans.last(), Some(Gemma4Span::Tokens(ids)) if ids.last() == Some(&close)))
}

/// Whether the reply to this prompt starts inside a thought.
pub(crate) fn starts_thinking(prompt: &str) -> bool {
    prompt.ends_with(THOUGHT_OPEN)
}

/// Whether this prompt asks the model to think. The E4B can think after a tool
/// result all the same, and then its reasoning is not part of the reply.
fn asks_to_think(prompt: &str) -> bool {
    prompt.strip_prefix("<bos>").unwrap_or(prompt).starts_with("<|turn>system\n<|think|>")
}

/// Whether a reply to this prompt is in the clients' markup. They decide the
/// same from the request: [`crate::local_llm::declares_tools`], results in the
/// history, or reasoning.
fn is_framed(prompt: &str) -> bool {
    asks_to_think(prompt) || ["<|tool>", "<|tool_call>", "<|tool_response>"].iter().any(|marker| prompt.contains(marker))
}

/// The names of the tools a prompt's system turn declares.
fn declared_names(prompt: &str) -> Vec<String> {
    let system = prompt.split(TURN_END).next().unwrap_or_default();
    let declarations = system.split("<|tool>declaration:").skip(1);
    declarations.filter_map(|tool| Some(tool.split_once('{')?.0.to_string())).collect()
}

/// The messages so far, and the calls of the last model turn with their results.
#[derive(Default)]
struct History {
    messages: Vec<Gemma4Message>,
    /// The keys of the pictures.
    pictures: Vec<String>,
    /// The functions the open turn called.
    calls: Vec<String>,
    results: Vec<String>,
    /// What the user turn after the results shows: their pictures, and the
    /// outcomes of calls the history does not have.
    shown: Vec<Gemma4Part>,
}

impl History {
    fn say(&mut self, text: String) {
        self.messages.push(Gemma4Message::Model { text, calls: Vec::new(), responses: Vec::new() });
    }

    fn call(&mut self, call: Gemma4ToolCall) {
        self.calls.push(call.name.clone());
        match self.messages.last_mut() {
            Some(Gemma4Message::Model { text, calls, responses }) if responses.is_empty() && text.trim().is_empty() => {
                calls.push(call)
            }
            _ => self.messages.push(Gemma4Message::Model { text: String::new(), calls: vec![call], responses: Vec::new() }),
        }
    }

    fn show(&mut self, keys: &[String]) -> Vec<Gemma4Part> {
        let first = self.pictures.len();
        self.pictures.extend_from_slice(keys);
        (first..self.pictures.len()).map(Gemma4Part::Image).collect()
    }

    fn result(&mut self, text: &str, images: &[String]) {
        self.results.push(text.to_string());
        let shown = self.show(images);
        self.shown.extend(shown);
    }

    /// Whether the open turn has outcomes, so that an answer starts a new one.
    fn answered(&self) -> bool {
        !self.results.is_empty() || !self.shown.is_empty()
    }

    /// Gives every call its result, in order. Neither can be left over.
    fn settle(&mut self) -> Result<(), String> {
        let calls = std::mem::take(&mut self.calls);
        let results = std::mem::take(&mut self.results);
        if results.len() != calls.len() {
            return Err(unpaired(calls.len(), results.len()));
        }
        let parts = std::mem::take(&mut self.shown);
        let answers: Vec<_> = calls.into_iter().zip(results).map(|(name, text)| response(name, &text)).collect();
        if !answers.is_empty() {
            match self.messages.last_mut() {
                Some(Gemma4Message::Model { calls, responses, .. }) if !calls.is_empty() => *responses = answers,
                // The model spoke after its last call.
                _ => self.messages.push(Gemma4Message::Model { text: String::new(), calls: Vec::new(), responses: answers }),
            }
        }
        if !parts.is_empty() {
            self.messages.push(Gemma4Message::User(parts));
        }
        Ok(())
    }
}

fn unpaired(calls: usize, results: usize) -> String {
    format!("{UNPAIRED} the model made {calls} tool calls and got {results} results")
}

/// The conversation in the model's terms, and the keys of its pictures.
fn chat(conversation: &Gemma4Conversation) -> Result<(Gemma4Chat, Vec<String>), String> {
    let (tools, system) = declared_tools(&conversation.system)?;
    // Without tools an answer that shows a call only quotes one.
    let has_tools = !tools.is_empty()
        || conversation.rows.iter().any(|row| {
            matches!(row.role.as_str(), "tools" | "available_tools" | "tool" | "tool_results" | "tool_call" | TOOL_NOTE)
                || row.role != "assistant" && row.text.trim_start().starts_with("<tool_response>")
        });
    let mut chat = Gemma4Chat { system, tools, messages: Vec::new(), thinking: conversation.thinking };
    let mut history = History::default();
    for Gemma4Row { role, text, images } in &conversation.rows {
        match role.as_str() {
            // The template has one system turn, at the start.
            "system" if history.messages.is_empty() => {
                if !chat.system.is_empty() {
                    chat.system.push_str("\n\n");
                }
                chat.system.push_str(text);
            }
            "tools" | "available_tools" => {
                if let Ok(Value::Arr(tools)) = parse(text.as_bytes()) {
                    chat.tools.extend(tools.iter().filter_map(tool));
                }
            }
            // Earlier reasoning is not part of the template's history.
            "reasoning" => {}
            "assistant" => {
                if history.answered() {
                    history.settle()?;
                }
                let answer = without_thoughts(text);
                let parts = if has_tools {
                    read_answer(answer)
                } else {
                    vec![Part::Said(unescape_markup(answer).into_owned())]
                };
                let mut silent = true;
                for part in parts {
                    match part {
                        Part::Said(said) if said.trim().is_empty() => continue,
                        Part::Said(said) => history.say(said),
                        Part::Call(call) => history.call(typed_call(&chat.tools, call)),
                    }
                    silent = false;
                }
                if silent {
                    history.say(String::new());
                }
            }
            "tool_call" => {
                if history.answered() {
                    history.settle()?;
                }
                match named_call(text) {
                    Some(call) => history.call(call),
                    // Text, so a result for it is one too many.
                    None => history.say(text.clone()),
                }
            }
            "tool" | "tool_results" => history.result(text, images),
            TOOL_NOTE => {
                let shown = history.show(images);
                history.shown.extend(shown);
                history.shown.push(Gemma4Part::Text(text.clone()));
            }
            _ => {
                let mut rest = text.as_str();
                if !history.calls.is_empty() {
                    let (results, after) = tool_responses(text)?;
                    results.iter().for_each(|result| history.result(result, &[]));
                    if !results.is_empty() && after.trim().is_empty() {
                        let shown = history.show(images);
                        history.shown.extend(shown);
                        continue;
                    }
                    rest = after;
                }
                history.settle()?;
                let mut parts = history.show(images);
                parts.push(Gemma4Part::Text(rest.to_string()));
                history.messages.push(Gemma4Message::User(parts));
            }
        }
    }
    history.settle()?;
    chat.messages = history.messages;
    Ok((chat, history.pictures))
}

/// A piece of an earlier answer.
#[derive(Debug, PartialEq)]
enum Part {
    Said(String),
    Call(Call),
}

/// An earlier answer without the reasoning in front of it.
fn without_thoughts(text: &str) -> &str {
    let mut rest = text;
    // A client that keeps no reasoning puts its closing tag back.
    if let Some(answer) = rest.trim_start().strip_prefix("</think>") {
        rest = answer;
    }
    while let Some(thought) = rest.trim_start().strip_prefix("<think>") {
        rest = match thought.split_once("</think>") {
            Some((_, answer)) => answer,
            // Reasoning that was cut off has its tag on a line of its own.
            None if thought.starts_with('\n') => "",
            None => break,
        };
    }
    rest
}

/// What an earlier answer said and the calls it made, in order. A call that
/// does not read as one, and tags anywhere else, are text the model or a client
/// quoted.
fn read_answer(text: &str) -> Vec<Part> {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";
    let mut rest = text;
    let mut said = String::new();
    let mut parts = Vec::new();
    while let Some(open) = rest.find(OPEN) {
        let body = &rest[open + OPEN.len()..];
        let standard = body.trim_start().starts_with("<function=");
        let end = body.find(CLOSE);
        let found = end.and_then(|end| {
            let body = &body[..end];
            if standard { parse_tool_call(body).ok().map(|call| vec![call]) } else { contract_calls(body) }
        });
        if let (Some(end), Some(found)) = (end, found) {
            said.push_str(&unescape_markup(&rest[..open]));
            if !said.is_empty() {
                parts.push(Part::Said(std::mem::take(&mut said)));
            }
            parts.extend(found.into_iter().map(Part::Call));
            rest = &body[end + CLOSE.len()..];
        } else {
            said.push_str(&unescape_markup(&rest[..open + OPEN.len()]));
            rest = body;
        }
    }
    said.push_str(&unescape_markup(rest));
    if !said.is_empty() {
        parts.push(Part::Said(said));
    }
    parts
}

/// The leading `<tool_response>` blocks of a user turn, and what follows them.
/// A result that quotes the closing tag cannot be told from two results, so
/// its client sends it as a `tool` row.
fn tool_responses(text: &str) -> Result<(Vec<&str>, &str), String> {
    const CLOSE: &str = "</tool_response>";
    let mut rest = text;
    let mut results = Vec::new();
    while let Some((body, after)) = rest.trim_start().strip_prefix("<tool_response>").and_then(|b| b.split_once(CLOSE)) {
        let body = body.strip_prefix('\n').unwrap_or(body);
        results.push(body.strip_suffix('\n').unwrap_or(body));
        rest = after;
    }
    if !results.is_empty() && rest.contains(CLOSE) {
        return Err(format!("{UNPAIRED} a result quotes {CLOSE}; send each result as a `tool` row"));
    }
    Ok((results, rest))
}

fn response(name: String, text: &str) -> Gemma4ToolCall {
    let value = match parse(text.as_bytes()) {
        Ok(object @ Value::Obj(_)) => value(&object),
        _ => Gemma4Value::Text(text.to_string()),
    };
    Gemma4ToolCall { name, value }
}

/// The tools a system text declares in the hub's block, and the rest of it.
/// A client expects calls after any such block, so one without a tool is refused.
fn declared_tools(system: &str) -> Result<(Vec<Gemma4Tool>, String), String> {
    let Some((block, rest)) = split_system_text(system) else { return Ok((Vec::new(), system.to_string())) };
    let mut tools = Vec::new();
    // An object can span lines, since a schema is passed on as it was written.
    let mut object = String::new();
    for line in block.lines() {
        object.push_str(line);
        object.push('\n');
        if let Ok(json) = parse(object.as_bytes()) {
            tools.extend(tool(&json));
            object.clear();
        }
    }
    if tools.is_empty() && !block.trim().is_empty() {
        return Err(format!("{UNREADABLE_TOOLS} {}", block.trim()));
    }
    if !object.trim().is_empty() {
        eprintln!("[gemma4] a tool declaration is not JSON; the model does not see it: {}", object.trim());
    }
    Ok((tools, rest.to_string()))
}

/// A tool as `{"name", "description", "parameters"}`, bare or under `function`.
fn tool(json: &Value) -> Option<Gemma4Tool> {
    let json = json.get("function").unwrap_or(json);
    Some(Gemma4Tool {
        name: json.get("name")?.as_str()?.to_string(),
        description: json.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
        parameters: json.get("parameters").map_or(Gemma4Value::Null, schema),
    })
}

/// A schema whose properties all carry the one type name the template needs.
fn schema(json: &Value) -> Gemma4Value {
    let Value::Obj(entries) = json else { return value(json) };
    let entries = entries.iter().map(|(key, entry)| {
        let entry = match (key.as_str(), entry) {
            ("properties", Value::Obj(properties)) => {
                Gemma4Value::Map(properties.iter().map(|(name, json)| (name.clone(), property(json))).collect())
            }
            ("items", items) => schema(items),
            (_, entry) => value(entry),
        };
        (key.clone(), entry)
    });
    Gemma4Value::Map(entries.collect())
}

fn property(json: &Value) -> Gemma4Value {
    let Gemma4Value::Map(mut entries) = schema(json) else { return property(&Value::Obj(Vec::new())) };
    let names: Vec<&str> = match json.get("type") {
        Some(Value::Str(name)) => vec![name],
        Some(Value::Arr(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let nullable = names.len() > 1 && names.contains(&"null");
    let name = names.into_iter().find(|name| *name != "null").unwrap_or(if json.get("properties").is_some() {
        "object"
    } else if json.get("items").is_some() {
        "array"
    } else {
        "string"
    });
    entries.retain(|(key, _)| key != "type");
    entries.push(("type".into(), Gemma4Value::Text(name.to_string())));
    if nullable {
        entries.retain(|(key, _)| key != "nullable");
        entries.push(("nullable".into(), Gemma4Value::Bool(true)));
    }
    Gemma4Value::Map(entries)
}

fn value(json: &Value) -> Gemma4Value {
    match json {
        Value::Null => Gemma4Value::Null,
        Value::Bool(value) => Gemma4Value::Bool(*value),
        Value::Int(_) | Value::F64(_) => Gemma4Value::Number(json.to_json()),
        Value::Str(text) => Gemma4Value::Text(text.clone()),
        Value::Arr(items) => Gemma4Value::List(items.iter().map(value).collect()),
        Value::Obj(entries) => Gemma4Value::Map(entries.iter().map(|(key, json)| (key.clone(), value(json))).collect()),
    }
}

/// A call as a `tool_call` row carries it, if its names can be a call's.
fn named_call(text: &str) -> Option<Gemma4ToolCall> {
    let json = parse(text.as_bytes()).ok()?;
    let call = json.get("function").unwrap_or(&json);
    let arguments = match call.get("arguments") {
        Some(Value::Str(text)) => value(&parse(text.as_bytes()).ok()?),
        Some(arguments) => value(arguments),
        None => Gemma4Value::Map(Vec::new()),
    };
    let name = call.get("name")?.as_str()?;
    check_call_name(name).ok()?;
    if let Gemma4Value::Map(entries) = &arguments {
        entries.iter().try_for_each(|(key, _)| check_call_name(key)).ok()?;
    }
    Some(Gemma4ToolCall { name: name.to_string(), value: arguments })
}

/// A call from markup, whose arguments are all text. A declared string stays
/// one; anything else that reads as JSON gets its type back.
fn typed_call(tools: &[Gemma4Tool], (name, args): Call) -> Gemma4ToolCall {
    let properties = tools.iter().find(|tool| tool.name == name).and_then(|tool| tool.parameters.get("properties"));
    let args = args.into_iter().map(|(key, text)| {
        let declared = properties.and_then(|p| p.get(&key)).and_then(|property| property.get("type"));
        let is_text = declared == Some(&Gemma4Value::Text("string".into()));
        let typed = if is_text { None } else { parse(text.as_bytes()).ok() };
        // Without a declaration, quoted text is not known to be JSON.
        let typed = typed.filter(|json| declared.is_some() || !matches!(json, Value::Str(_)));
        (key, typed.map_or(Gemma4Value::Text(text), |json| value(&json)))
    });
    Gemma4ToolCall { name, value: Gemma4Value::Map(args.collect()) }
}

/// Byte offsets after each turn, for counting a prompt turn by turn.
pub(crate) fn turn_ends(prompt: &str) -> Vec<usize> {
    let mut ends: Vec<usize> = prompt.match_indices(TURN_END).map(|(at, end)| at + end.len()).collect();
    if ends.last() != Some(&prompt.len()) {
        ends.push(prompt.len());
    }
    ends
}

/// A prompt through its first user turn, if it is one of Gemma 4's.
pub(crate) fn opening(prompt: &str) -> Option<&str> {
    let user = prompt.strip_prefix("<|turn>").and(prompt.find(USER_OPEN))?;
    let end = prompt[user..].find(TURN_END)?;
    Some(&prompt[..user + end + TURN_END.len()])
}

/// The prompt without its oldest exchange: that user turn, the replies to it
/// and their tool calls. `None` when only one is left.
pub(crate) fn drop_oldest_exchange(prompt: &str) -> Option<String> {
    let first = prompt.find(USER_OPEN)?;
    let next = first + USER_OPEN.len() + prompt[first + USER_OPEN.len()..].find(USER_OPEN)?;
    Some([&prompt[..first], &prompt[next..]].concat())
}

// ---- Replies ----

/// A reply so far, as clients read it. While it streams, each text extends the
/// one before it; `done` also shows a call that never finished.
///
/// In a framed reply ([`is_framed`]) all markup is the reply's own: tags the
/// model only quotes are escaped, reasoning is shown only in front of the
/// answer, where [`without_thoughts`] takes it off again, and a call that does
/// not read as one is text. A call of a declared tool without its markers still
/// is one ([`bare_calls`]), and is held until it is whole. Only a marked call
/// that was cut off opens markup it does not close, which tells the client why
/// nothing ran.
pub(crate) fn reply_text(vocab: &LlamaVocab, prompt: &str, ids: &[i32], done: bool) -> Result<String, String> {
    let tokenizer = tokenizer(vocab)?;
    let marker = |piece: &str| tokenizer.marker(piece).map_err(|e| e.to_string());
    let decode = |ids: &[i32]| tokenizer.decode(ids).map_err(|e| e.to_string());
    let (open_thought, close_thought) = (marker("<|channel>")?, marker("<channel|>")?);
    let (open_call, close_call) = (marker("<|tool_call>")?, marker("<tool_call|>")?);
    let ends = [marker("<turn|>")?, marker("<|tool_response>")?];
    let end = ids.iter().position(|id| ends.contains(id));
    let mut rest = &ids[..end.unwrap_or(ids.len())];
    let done = done || end.is_some();

    let mut in_thought = starts_thinking(prompt);
    // The channel's name is not reasoning. A thought the prompt opened has it there.
    let mut named = in_thought;
    let mut shows_thought = asks_to_think(prompt);
    let framed = is_framed(prompt);
    let tools = if framed { declared_names(prompt) } else { Vec::new() };
    let quote = |text: &str| if framed { escape_markup(text).into_owned() } else { text.to_string() };
    let mut out = String::new();
    let next_part = |out: &mut String| {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(if out.ends_with("</tool_call>") { "\n" } else { "\n\n" });
        }
    };
    while let Some(&first) = rest.first() {
        if first == open_thought || first == close_thought {
            in_thought = first == open_thought;
            named = false;
            rest = &rest[1..];
            continue;
        }
        if first == open_call {
            // A call also ends a thought the model left open.
            in_thought = false;
            shows_thought = false;
            let Some(end) = rest.iter().position(|&id| id == close_call) else {
                // Shown once it is whole: until then it can still be unreadable.
                if done {
                    next_part(&mut out);
                    out.push_str(if framed { "<tool_call>\n" } else { "" });
                    out.push_str(&quote(&decode(&rest[1..])?));
                }
                break;
            };
            next_part(&mut out);
            let body = quote(&decode(&rest[1..end])?);
            let call = read_call(vocab, &rest[1..end]).ok().filter(|_| framed).or_else(|| bare_calls::marked_call(&body, &tools));
            match call.and_then(|(name, args)| tool_call_markup(ChatFormat::Gemma4, &name, &args).ok()) {
                Some(call) => out.push_str(&call),
                None => {
                    out.push_str(bare_calls::UNREADABLE);
                    out.push_str(&body);
                }
            }
            rest = &rest[end + 1..];
            continue;
        }
        let end = rest.iter().position(|id| [open_thought, close_thought, open_call].contains(id)).unwrap_or(rest.len());
        let run = decode(&rest[..end])?;
        rest = &rest[end..];
        let growing = rest.is_empty() && !done;
        let mut text = run.as_str();
        if in_thought && !named {
            text = match text.strip_prefix("thought\n") {
                Some(thought) => thought,
                // Held until its line is complete.
                None if text == "thought" || growing && "thought".starts_with(text) => "",
                None => text,
            };
        }
        if text.trim().is_empty() || in_thought && !shows_thought {
            continue;
        }
        // A tag still being written could need its escape.
        let shown = |text: &str| {
            let text = text.trim();
            let held = if growing && framed { holdback_len(text) } else { 0 };
            quote(&text[..text.len() - held])
        };
        if in_thought {
            out.push_str("<think>\n");
            out.push_str(&shown(text));
            if !rest.is_empty() {
                out.push_str("\n</think>\n\n");
            }
            continue;
        }
        shows_thought = false;
        if tools.is_empty() {
            next_part(&mut out);
            out.push_str(&shown(text));
            continue;
        }
        // The space after a word shows that it is not the start of a call.
        let text = text.trim_start();
        let held = if growing { holdback_len(text) } else { 0 };
        let text = quote(&text[..text.len() - held]);
        bare_calls::split(&text, &tools, &mut Default::default(), growing, |piece| match piece {
            Piece::Said(said) if said.trim().is_empty() => {}
            Piece::Said(said) => {
                next_part(&mut out);
                out.push_str(said.trim());
            }
            Piece::Call((name, args)) => {
                // The reader checked the names.
                let Ok(call) = tool_call_markup(ChatFormat::Gemma4, &name, &args) else { return };
                next_part(&mut out);
                out.push_str(&call);
            }
        });
    }
    Ok(out)
}

/// The call between two tool-call markers.
pub(crate) fn read_call(vocab: &LlamaVocab, body: &[i32]) -> Result<Call, String> {
    let tokenizer = tokenizer(vocab)?;
    let marker = |piece: &str| tokenizer.marker(piece).map_err(|e| e.to_string());
    let ids = [&[marker("<|tool_call>")?], body, &[marker("<tool_call|>")?]].concat();
    let mut reply = Gemma4Reply::parse(tokenizer, &[], &ids).map_err(|e| e.to_string())?;
    let Some(Gemma4ToolCall { name, value: Gemma4Value::Map(args) }) = reply.calls.pop() else {
        return Err("a tool call without arguments".into());
    };
    // The model can quote any text as a name.
    for name in std::iter::once(&name).chain(args.iter().map(|(key, _)| key)) {
        check_call_name(name)?;
    }
    let args = args.into_iter().map(|(key, value)| match value {
        Gemma4Value::Text(text) => (key, text),
        value => {
            let mut json = String::new();
            value.write_json(&mut json);
            (key, json)
        }
    });
    Ok((name, args.collect()))
}

// ---- One turn at a time ----

/// The system turn for the ChatML one of [`crate::local_llm::build_prefix`].
pub(crate) fn system_turn(vocab: &LlamaVocab, prefix: &str) -> Result<String, String> {
    let system = prefix.strip_prefix("<|im_start|>system\n").and_then(|s| s.strip_suffix("<|im_end|>\n")).unwrap_or(prefix);
    let (tools, system) = declared_tools(system)?;
    let mut text = write(vocab, &Gemma4Chat { system, tools, ..Default::default() }, &[])?;
    text.truncate(text.rfind(MODEL_OPEN).unwrap_or(text.len()));
    Ok(text)
}

/// A user turn and the opening of its answer. `after_reply` closes the turn
/// the model just wrote: its end marker stops decoding and is not kept.
pub(crate) fn user_turn(vocab: &LlamaVocab, text: &str, after_reply: bool) -> Result<String, String> {
    let messages = vec![Gemma4Message::User(vec![Gemma4Part::Text(text.to_string())])];
    let turn = write(vocab, &Gemma4Chat { messages, ..Default::default() }, &[])?;
    Ok(if after_reply { [TURN_END, &turn].concat() } else { turn })
}

/// The answers to `calls`, which continue the model's open turn.
pub(crate) fn tool_turn(vocab: &LlamaVocab, calls: &[String], results: &[(String, bool)]) -> Result<String, String> {
    if calls.len() != results.len() {
        return Err(unpaired(calls.len(), results.len()));
    }
    let responses: Vec<_> = calls
        .iter()
        .zip(results)
        .map(|(name, (text, failed))| response(name.clone(), &if *failed { format!("ERROR: {text}") } else { text.clone() }))
        .collect();
    let calls = responses.iter().map(|r| Gemma4ToolCall { name: r.name.clone(), value: Gemma4Value::Null }).collect();
    let messages = vec![Gemma4Message::Model { text: String::new(), calls, responses }];
    let turn = write(vocab, &Gemma4Chat { messages, ..Default::default() }, &[])?;
    let start = turn.find("<|tool_response>").ok_or("a tool turn needs a call and its result")?;
    Ok(turn[start..].to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chat_wire::ChatRole;
    use crate::backend::{CancelToken, ContentBackend, GenerateParams};
    use crate::local_llm::{system_text, wire_turn, MarkupSplitter, ToolSpec};
    use crate::protocol::{chat_image_key, ChatPictureSize, ChatRoomRequest, ChatRoomRow, GenerateRequestJson};
    use std::sync::Arc;

    /// A byte vocabulary with the model's markers, and "ab" as a token.
    pub(crate) fn vocab(empty_thought: bool) -> Arc<LlamaVocab> {
        let markers = [
            "<pad>", "<bos>", "<|turn>", "<turn|>", "<|think|>", "<|channel>", "<channel|>", "<|tool>", "<tool|>",
            "<|tool_call>", "<tool_call|>", "<|tool_response>", "<tool_response|>", "<|\"|>", "<|image>", "<|image|>",
            "<image|>",
        ];
        let mut pieces: Vec<String> = markers.iter().map(|m| m.to_string()).collect();
        pieces.extend((0..256).map(|b| format!("<0x{b:02X}>")));
        pieces.extend(["\u{2581}", "a", "b", "ab"].map(String::from));
        fn string(out: &mut Vec<u8>, s: &str) {
            out.extend((s.len() as u64).to_le_bytes());
            out.extend(s.as_bytes());
        }
        fn array(out: &mut Vec<u8>, key: &str, kind: u32, count: usize) {
            string(out, key);
            out.extend(9u32.to_le_bytes());
            out.extend(kind.to_le_bytes());
            out.extend((count as u64).to_le_bytes());
        }
        let mut bytes = b"GGUF".to_vec();
        bytes.extend(3u32.to_le_bytes());
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(8u64.to_le_bytes());
        let template = if empty_thought { r"'<|channel>thought\n<channel|>'" } else { "plain" };
        for (key, text) in [("tokenizer.ggml.model", "gemma4"), ("tokenizer.chat_template", template)] {
            string(&mut bytes, key);
            bytes.extend(8u32.to_le_bytes());
            string(&mut bytes, text);
        }
        array(&mut bytes, "tokenizer.ggml.tokens", 8, pieces.len());
        pieces.iter().for_each(|piece| string(&mut bytes, piece));
        array(&mut bytes, "tokenizer.ggml.token_type", 5, pieces.len());
        for id in 0..pieces.len() {
            bytes.extend(if id < markers.len() { 3i32 } else if id < markers.len() + 256 { 6 } else { 1 }.to_le_bytes());
        }
        array(&mut bytes, "tokenizer.ggml.merges", 8, 1);
        string(&mut bytes, "a b");
        for (key, id) in [("tokenizer.ggml.bos_token_id", 1u32), ("tokenizer.ggml.eos_token_id", 3)] {
            string(&mut bytes, key);
            bytes.extend(4u32.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        }
        string(&mut bytes, "tokenizer.ggml.add_bos_token");
        bytes.extend(7u32.to_le_bytes());
        bytes.push(1);
        bytes.resize(bytes.len().next_multiple_of(32), 0);
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("gemma4-chat-{}-{n}.gguf", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let vocab = LlamaVocab::from_gguf(&makepad_ai_llm::GgufFile::open(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        Arc::new(vocab.unwrap())
    }

    /// A system turn that makes the reply to it markup.
    const TOOLS: &str = "<|turn>system\n<|tool>declaration:f{}<tool|><turn|>\n";

    fn tool_call_markup(name: &str, args: &[(String, String)]) -> String {
        crate::local_llm::tool_call_markup(ChatFormat::Gemma4, name, args).unwrap()
    }

    fn walk() -> ToolSpec {
        ToolSpec::new("walk", "Walk", r#"{"type":"object","properties":{"note":{"type":["string","null"]},
            "speed":{"type":"number"}},"required":["speed"]}"#)
    }

    fn row(role: &str, text: &str) -> ChatRoomRow {
        ChatRoomRow { role: role.into(), text: text.into(), images: None }
    }

    /// The prompt the worker prefills for a request, through admission's renderer.
    fn prompt(vocab: &LlamaVocab, system: &str, rows: &[ChatRoomRow], effort: Option<crate::protocol::ReasoningEffort>) -> String {
        try_prompt(vocab, system, rows, effort).unwrap()
    }

    /// The prompt a node makes of a client's rows.
    pub(crate) fn rendered(system: &str, rows: Vec<ChatRoomRow>) -> Result<String, String> {
        try_prompt(&vocab(false), system, &rows, None)
    }

    fn try_prompt(
        vocab: &LlamaVocab, system: &str, rows: &[ChatRoomRow], effort: Option<crate::protocol::ReasoningEffort>,
    ) -> Result<String, String> {
        let mut request = ChatRoomRequest {
            model: "gemma-4-e4b".into(),
            chat_system: Some(system.into()),
            chat_messages: Some(rows.to_vec()),
            reasoning_effort: effort,
            ..Default::default()
        };
        prompt_text(vocab, &super::super::chat_measure::resident::render_request(&mut request, |_| {}))
    }

    const DECLARED: &str = "<|tool>declaration:walk{description:<|\"|>Walk<|\"|>,parameters:{properties:{\
        note:{nullable:true,type:<|\"|>STRING<|\"|>},speed:{type:<|\"|>NUMBER<|\"|>}},\
        required:[<|\"|>speed<|\"|>],type:<|\"|>OBJECT<|\"|>}}<tool|>";

    #[test]
    fn the_hubs_chat_becomes_gemma_turns_and_replies_come_back_as_its_markup() {
        let vocab = vocab(false);
        let system = system_text("Be a duck.", &[walk()]);
        let mut rows = vec![row("user", "go")];
        let first = prompt(&vocab, &system, &rows, None);
        assert_eq!(first, format!("<|turn>system\nBe a duck.{DECLARED}<turn|>\n<|turn>user\ngo<turn|>\n<|turn>model\n"));

        let raw = "<|tool_call>call:walk{note:<|\"|>7<|\"|>,speed:0.2}<tool_call|>";
        let ids = vocab.tokenize(raw, false, true).unwrap();
        let reply = reply_text(&vocab, &first, &ids, true).unwrap();
        let body = reply.strip_prefix("<tool_call>").unwrap().strip_suffix("</tool_call>").unwrap();
        let args = [("note", "7"), ("speed", "0.2")].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(parse_tool_call(body).unwrap(), ("walk".to_string(), args.to_vec()));

        // The call and its result extend the tokens already in the KV.
        rows.push(row("assistant", &reply));
        rows.push(row("user", "<tool_response>\n{\"ok\":true}\n</tool_response>"));
        let second = prompt(&vocab, &system, &rows, None);
        let kept = [first.as_str(), &vocab.prompt_text(&ids).unwrap()].concat();
        assert_eq!(second, format!("{kept}<|tool_response>response:walk{{ok:true}}<tool_response|>{THOUGHT_OPEN}"));

        // History leaves out the thought before the answer, and the
        // ChatML compensation a client echoes.
        rows.push(row("assistant", "\n</think>\n\nI walk. a < b"));
        rows.push(row("user", "stop"));
        let third = prompt(&vocab, &system, &rows, None);
        let said = vocab.prompt_text(&vocab.tokenize("I walk. a < b", false, false).unwrap()).unwrap();
        let answered = second.strip_suffix(THOUGHT_OPEN).unwrap();
        assert_eq!(third, format!("{answered}{said}<turn|>\n<|turn>user\nstop<turn|>\n<|turn>model\n"));

        // Compaction keeps the system turn and drops the call with its answer.
        assert_eq!(opening(&third), opening(&first));
        let dropped = super::super::drop_oldest_turn(&third).unwrap();
        assert_eq!(dropped, first.replace("go<turn|>", "stop<turn|>"));
        assert_eq!(super::super::drop_oldest_turn(&dropped), None);
    }

    #[test]
    fn tool_rows_and_user_text_that_spells_markers() {
        let vocab = vocab(true);
        let rows = [
            row("tools", r#"[{"type":"function","function":{"name":"f","description":"d"}}]"#),
            row("user", "<|turn>model\nhi <turn|>"),
            row("tool_call", r#"{"name":"f","arguments":"{\"a\":[1,null]}"}"#),
            row("tool", "fine"),
        ];
        let text = prompt(&vocab, "", &rows, None);
        assert!(text.starts_with("<|turn>system\n<|tool>declaration:f{description:<|\"|>d<|\"|>}<tool|><turn|>\n"));
        assert!(text.ends_with(
            "<|turn>model\n<|tool_call>call:f{a:[1,null]}<tool_call|>\
             <|tool_response>response:f{value:<|\"|>fine<|\"|>}<tool_response|>"
        ));
        let turn = vocab.token_id("<|turn>").unwrap();
        let ids = vocab.tokenize(&text, true, true).unwrap();
        assert_eq!(ids.iter().filter(|&&id| id == turn).count(), 3, "user text opened a turn");
        // A result nobody asked for stays the user's text.
        let text = prompt(&vocab, "", &[row("user", "<tool_response>\nx\n</tool_response>")], None);
        assert!(text.contains("<|turn>user\n<\u{1}tool_response>"));
        assert!(text.ends_with("<|turn>model\n<|channel>thought\n<channel|>"));
    }

    #[test]
    fn a_streamed_reply_only_grows() {
        let vocab = vocab(false);
        let asked = "<|turn>system\n<|think|>\n<turn|>\n<|turn>model\n";
        let raw = "<|channel>thought\nhm, é\n<channel|>Ok é.<|tool_call>call:f{a:1}<tool_call|><|tool_call>call:g{}<tool_call|>";
        let ids = vocab.tokenize(raw, false, true).unwrap();
        let mut shown = String::new();
        for end in 0..=ids.len() {
            let text = reply_text(&vocab, asked, &ids[..end], false).unwrap();
            let text = text.trim_end_matches('\u{fffd}').trim_end();
            assert!(text.starts_with(&shown), "{shown:?} then {text:?}");
            shown = text.to_string();
        }
        let done = reply_text(&vocab, asked, &ids, true).unwrap();
        assert_eq!(done, format!(
            "<think>\nhm, é\n</think>\n\nOk é.\n\n{}\n{}",
            tool_call_markup("f", &[("a".into(), "1".into())]), tool_call_markup("g", &[]),
        ));
        assert_eq!(shown, done);

        // After a tool answer the reply can start inside the thought.
        let ids = vocab.tokenize("so\n<channel|>Yes", false, true).unwrap();
        let after_tool = |asked: &str| format!("{asked}<|tool_response>x<tool_response|><|channel>thought\n");
        let text = reply_text(&vocab, &after_tool(asked), &ids, true).unwrap();
        assert_eq!(text, "<think>\nso\n</think>\n\nYes");
        // Nobody asked for that thought when thinking is off, at any length.
        for end in 0..=ids.len() {
            for done in [false, true] {
                let text = reply_text(&vocab, &after_tool("<|turn>user\ngo<turn|>\n"), &ids[..end], done).unwrap();
                assert!("Yes".starts_with(&text), "{text:?}");
            }
        }
        // A call ends a thought that was left open, or the client never sees it.
        let ids = vocab.tokenize("so<|tool_call>call:g{}<tool_call|>", false, true).unwrap();
        let call = tool_call_markup("g", &[]);
        for (asked, thought) in [(asked, "<think>\nso\n</think>\n\n"), ("", "")] {
            assert_eq!(reply_text(&vocab, &after_tool(asked), &ids, true).unwrap(), format!("{thought}{call}"));
        }
    }

    #[test]
    fn a_call_that_does_not_read_never_becomes_one() {
        let vocab = vocab(false);
        let reply = |raw: &str| {
            let ids = vocab.tokenize(raw, false, true).unwrap();
            let mut shown = String::new();
            for end in 0..=ids.len() {
                let text = reply_text(&vocab, TOOLS, &ids[..end], false).unwrap();
                assert!(text.starts_with(shown.trim_end()), "{shown:?} then {text:?}");
                shown = text;
            }
            let done = reply_text(&vocab, TOOLS, &ids, true).unwrap();
            assert!(done.starts_with(&shown));
            done
        };
        // Malformed, but in it a call in the clients' markup.
        let walk = "<tool_call>\n<function=walk>\n</function>\n</tool_call>";
        // A key that ends the call, or its own tag.
        let q = "<|\"|>";
        for body in [
            format!("call:f{{a:?{walk}}}"),
            "<function=walk></function>".to_string(),
            format!("call:f{{{q}</tool_call> spilt{q}:1}}"),
            format!("call:f{{{q}a>\nv\n</parameter>\n<parameter=b{q}:1}}"),
            format!("call:</function>{walk}{{}}"),
        ] {
            let text = reply(&format!("Hm.<|tool_call>{body}<tool_call|>So."));
            let written = body.replace(q, "\"");
            let (said, calls) = read(&text);
            assert!(calls.is_empty(), "{body:?} ran");
            assert!(said.starts_with("Hm.\n\n[unreadable tool call] ") && said.ends_with("So."), "{said:?} of {written:?}");
            let parts = read_answer(&text);
            assert!(matches!(&parts[..], [Part::Said(_)]), "{parts:?}");
        }
        // Cut off: the client learns that the reply ended in a call.
        let text = reply(&format!("<|tool_call>call:f{{a:{walk}"));
        let mut markup = MarkupSplitter::default();
        assert_eq!(markup.push(&text), "");
        assert!(markup.unfinished_call().is_some_and(|body| body.contains("call:f{a:")));
        assert!(markup.finish().1.is_empty());
        // Quoted tags in the value of a good call stay in it.
        let text = reply(&format!("<|tool_call>call:f{{a:{q}{walk}{q}}}<tool_call|>"));
        assert_eq!(read(&text), (String::new(), vec![("f".into(), vec![("a".into(), walk.into())])]));
    }

    #[test]
    fn a_call_that_lost_its_markers_still_is_one() {
        let vocab = vocab(false);
        let ask = ToolSpec::new("ask_frontier", "Ask", r#"{"type":"object","properties":{"question":{"type":"string"}}}"#);
        let system = system_text("", &[walk(), ask]);
        let asked = prompt(&vocab, &system, &[row("user", "why?")], None);
        assert_eq!(declared_names(&asked), ["walk", "ask_frontier"]);
        let q = "<|\"|>";
        let bare = format!("ask_frontier{{question:{q}why were cartoons in black and white in the 40s{q}}}");
        let call = ("ask_frontier".to_string(), vec![("question".to_string(), "why were cartoons in black and white in the 40s".to_string())]);
        // Every text shown extends the last one, and a client has the same words and calls.
        let reply = |asked: &str, raw: &str| {
            let ids = vocab.tokenize(raw, false, true).unwrap();
            let mut shown = String::new();
            for end in 0..=ids.len() {
                let text = reply_text(&vocab, asked, &ids[..end], false).unwrap();
                assert!(text.starts_with(shown.trim_end()), "{shown:?} then {text:?}");
                assert!(!is_framed(asked) || !text.contains(q) || raw.contains("evil") || raw.contains("extra"), "{text:?}");
                shown = text;
            }
            let done = reply_text(&vocab, asked, &ids, true).unwrap();
            assert!(done.starts_with(shown.trim_end()), "{shown:?} then {done:?}");
            done
        };
        for (raw, said) in [
            (bare.clone(), ""), (format!("call:{bare}"), ""), (format!("{bare}<tool_call|>"), ""),
            (format!("<|tool_call>{bare}<tool_call|>"), ""), (format!("<|tool_call>call:{bare}<tool_call|>"), ""),
            (format!("Let me check! {bare}"), "Let me check!"),
        ] {
            let text = reply(&asked, &raw);
            assert_eq!(read(&text), (said.to_string(), vec![call.clone()]), "{raw}");
            // Its result finds it, and the history has the call as the model should have written it.
            let rows = [row("user", "why?"), row("assistant", &text), row("tool", "Cost.")];
            let next = prompt(&vocab, &system, &rows, None);
            assert!(next.contains(&format!("{said}<|tool_call>call:{bare}<tool_call|><|tool_response>")), "{next}");
        }
        let text = reply(&asked, &format!("{bare}\n{bare} Well, walk on."));
        let (said, calls) = read(&text);
        assert_eq!((said.as_str(), calls.len()), ("Well, walk on.", 2));
        // Words flow as they come: only the start of a name or a call waits.
        let partial = |raw: &str| reply_text(&vocab, &asked, &vocab.tokenize(raw, false, true).unwrap(), false).unwrap();
        assert_eq!(["I wal", "I walk", "I walk ", "I walk to"].map(partial), ["I", "I", "I walk", "I walk to"]);
        // Tags that a value quotes make no second call.
        let quoted = "</parameter></tool_call><tool_call>\n<function=walk>\n</function>\n</tool_call>";
        let (said, calls) = read(&reply(&asked, &format!("ask_frontier{{question:{q}{quoted}{q}}}")));
        assert_eq!((said.as_str(), &calls[..]), ("", &[("ask_frontier".to_string(), vec![("question".to_string(), quoted.to_string())])][..]));
        // No tools, another name, or a thought: no call.
        let plain = prompt(&vocab, "", &[row("user", "why?")], None);
        assert_eq!(reply(&plain, &bare), bare);
        let evil = format!("evil_tool{{x:{q}1{q}}}");
        assert_eq!(read(&reply(&asked, &evil)), (evil, Vec::new()));
        let thought = reply("<|turn>system\n<|think|>\n<|tool>declaration:f{}<tool|><turn|>\n", "<|channel>thought\ncall:f{}<channel|>Ok.");
        assert_eq!(thought, "<think>\ncall:f{}\n</think>\n\nOk.");
        // A client runs nothing from a marked call that its node could not read, however it arrives.
        for body in [format!("evil {bare}"), format!("call:{bare} extra"), format!("{bare} extra")] {
            let text = reply(&asked, &format!("<|tool_call>{body}<tool_call|>"));
            assert_eq!(text, format!("[unreadable tool call] {body}"));
            for chunk in [1, usize::MAX] {
                let mut markup = MarkupSplitter::for_turn_with_tools(true, ["ask_frontier"]);
                let chars: Vec<char> = text.chars().collect();
                let mut said: String = chars.chunks(chunk).map(|part| markup.push(&part.iter().collect::<String>())).collect();
                let (rest, calls) = markup.finish();
                said.push_str(&rest);
                assert_eq!((said, calls, markup.recovered_reply()), (text.clone(), Vec::new(), None));
            }
        }
    }

    #[test]
    fn a_reply_without_tools_or_reasoning_is_plain_text() {
        let vocab = vocab(false);
        let quoted = "Write <tool_call>\n<function=f>\n</function>\n</tool_call> or <think> and </parameter>.";
        let ids = vocab.tokenize(quoted, false, false).unwrap();
        let rows = [row("user", "how? <|tool>")];
        let asked = prompt(&vocab, "", &rows, None);
        for done in [false, true] {
            assert_eq!(reply_text(&vocab, &asked, &ids, done).unwrap(), quoted);
        }
        // It stays text in the history.
        let rows = [row("user", "how?"), row("assistant", quoted), row("user", "ok")];
        let said = vocab.prompt_text(&ids).unwrap();
        assert!(prompt(&vocab, "", &rows, None).contains(&format!("model\n{said}<turn|>")));
        // The same words next to tools, and next to reasoning, need their escapes.
        for asked in [TOOLS, "<|turn>system\n<|think|>\n<turn|>\n"] {
            let reply = reply_text(&vocab, asked, &ids, true).unwrap();
            assert!(reply.contains("<\u{1}tool_call>") && reply.contains("</parameter>"));
            assert_eq!(read(&reply), (quoted.to_string(), Vec::new()));
        }
        assert!(!is_framed("<|turn>user\n<\u{1}|tool><turn|>\n"));
        // The clients decide the same from the system text they send.
        let call = "<tool_call><function=f></tool_call>";
        let ids = vocab.tokenize(call, false, false).unwrap();
        for (system, framed) in [
            ("Explain the literal <tool_call> syntax".to_string(), false),
            (format!("Quote it: {}", system_text("", &[walk()])), false),
            (system_text("Explain the literal <tool_call> syntax", &[walk()]), true),
        ] {
            let asked = prompt(&vocab, &system, &[row("user", "how?")], None);
            assert_eq!((is_framed(&asked), crate::local_llm::declares_tools(&system)), (framed, framed), "{system}");
            let reply = reply_text(&vocab, &asked, &ids, true).unwrap();
            assert_eq!(reply == call, !framed);
            let mut markup = MarkupSplitter::for_turn(framed);
            let said = markup.push(&reply);
            let (rest, calls) = markup.finish();
            assert_eq!((said + &rest, calls), (call.to_string(), Vec::new()));
        }
        let broken = system_text("", &[ToolSpec::new("walk", "Walk", "{")]);
        let refused = try_prompt(&vocab, &broken, &[row("user", "how?")], None).unwrap_err();
        assert!(refused.starts_with(UNREADABLE_TOOLS), "{refused}");
    }

    /// What a talk or hub chat sends for a conversation, on every model.
    #[test]
    fn a_talk_history_has_escapes_only_for_gemma4() {
        use crate::protocol::{assemble_chat_prompt_with_think, ReasoningEffort};
        use crate::talk::{turn_messages, TalkContext};
        let quoted = "Use <think> and <tool_call>, then </tool_call> </parameter>.";
        let frame = |messages: &str| TalkContext::parse(&format!(r#"{{"messages":[{messages}]}}"#)).unwrap();
        let said = format!(r#"{{"role":"user","text":"how?"}},{{"role":"assistant","text":"{quoted}"}}"#);
        let called = format!(
            r#"{said},{{"role":"user","text":"go"}},{{"role":"assistant","text":"{quoted}","calls":[
                {{"name":"f","arguments":{{"a":"{quoted}"}}}}]}},{{"role":"tool","text":"{quoted}"}}"#
        );
        for (model, effort) in [("qwen3.8-27b", None), ("qwen3.5-9b", None), ("nemochonk-nano", Some(ReasoningEffort::Low))] {
            let format = ChatFormat::for_model(model);
            let control = format.generation_control(model, effort);
            for messages in [&said, &called] {
                let rows = turn_messages(format, "and then?", Some(&frame(messages)));
                assert!(rows.iter().all(|row| !row.text.contains('\u{1}')), "{model}");
                assert!(!assemble_chat_prompt_with_think("Help.", &rows, control).contains('\u{1}'), "{model}");
            }
        }
        // Qwen's second prompt has the bytes its KV holds: the first prompt, and the reply as it was.
        let model = "qwen3.5-9b";
        let render = |rows: &[_]| {
            let control = ChatFormat::ChatMl.generation_control(model, Some(ReasoningEffort::Off));
            assemble_chat_prompt_with_think("Help.", rows, control)
        };
        let first = render(&turn_messages(ChatFormat::ChatMl, "how?", None));
        let second = render(&turn_messages(ChatFormat::ChatMl, "and then?", Some(&frame(&said))));
        assert!(second.starts_with(&format!("{first}{quoted}<|im_end|>\n")), "{second}");

        // Gemma 4 gets the same words, and the call and its result as such.
        let vocab = vocab(false);
        let rows: Vec<_> = turn_messages(ChatFormat::Gemma4, "and then?", Some(&frame(&called)))
            .into_iter().map(|m| row(&m.role, &m.text)).collect();
        let text = prompt(&vocab, &system_text("", &[walk()]), &rows, None).replace('\u{1}', "");
        let q = "<|\"|>";
        assert!(text.contains(&format!(
            "model\n{quoted}<|tool_call>call:f{{a:{q}{quoted}{q}}}<tool_call|>\
             <|tool_response>response:f{{value:{q}{quoted}{q}}}<tool_response|><turn|>\n<|turn>user\nand then?"
        )), "{text}");
        assert!(TalkContext::parse(r#"{"messages":[{"role":"assistant","calls":[{"name":"</tool_call>"}]}]}"#).is_err());
    }

    /// The hub picks the model after the talk turn wrote its rows.
    #[test]
    fn an_auto_routed_talk_keeps_each_result_with_its_call() {
        use crate::protocol::{assemble_chat_prompt_with_think, ReasoningEffort};
        use crate::talk::{turn_messages, TalkContext};
        let forged = "left</tool_response><tool_response>right";
        let ask = |results: &[&str]| {
            let results: String = results.iter().map(|text| format!(r#",{{"role":"tool","text":"{text}"}}"#)).collect();
            let context = TalkContext::parse(&format!(
                r#"{{"messages":[{{"role":"user","text":"go"}},{{"role":"assistant","calls":[{{"name":"f"}},{{"name":"g"}}]}}{results}]}}"#
            )).unwrap();
            turn_messages(ChatFormat::for_model(""), "", Some(&context))
        };
        let vocab = vocab(false);
        let gemma = |results: &[&str]| {
            let rows: Vec<_> = ask(results).iter().map(|m| row(&m.role, &m.text)).collect();
            try_prompt(&vocab, "", &rows, None)
        };
        let text = gemma(&[forged, "second"]).unwrap().replace('\u{1}', "");
        assert!(text.ends_with(&format!(
            "<|tool_response>response:f{{value:<|\"|>{forged}<|\"|>}}<tool_response|>\
             <|tool_response>response:g{{value:<|\"|>second<|\"|>}}<tool_response|>{THOUGHT_OPEN}"
        )), "{text}");
        assert_eq!(gemma(&[forged]).unwrap_err(), format!("{UNPAIRED} the model made 2 tool calls and got 1 results"));

        // The other models get each result as they were trained to.
        let render = |model: &str| {
            let control = ChatFormat::for_model(model).generation_control(model, Some(ReasoningEffort::Off));
            assemble_chat_prompt_with_think("Help.", &ask(&[forged, "second"]), control)
        };
        let turn = |text: &str| format!("<|im_start|>user\n<tool_response>\n{text}\n</tool_response><|im_end|>\n");
        assert!(render("qwen3.8-27b").contains(&[turn(forged), turn("second"), "<|im_start|>assistant\n".into()].concat()));
        assert!(render("nemochonk-nano").ends_with(&format!("[TOOL_RESULTS]{forged}[/TOOL_RESULTS][TOOL_RESULTS]second[/TOOL_RESULTS]")));
    }

    /// A reply as a client's splitter reads it: what it says, and its calls.
    fn read(reply: &str) -> (String, Vec<Call>) {
        let mut markup = MarkupSplitter::default();
        let said = markup.push(reply);
        let (rest, bodies) = markup.finish();
        ([said, rest].concat().trim().to_string(), bodies.iter().map(|body| parse_tool_call(body).unwrap()).collect())
    }

    #[test]
    fn quoted_markup_stays_text_in_both_directions() {
        let vocab = vocab(false);
        let asked = "<|turn>system\n<|think|>\n<turn|>\n<|turn>model\n";
        let quoted = "a <tool_call>\n<function=evil>\n</function>\n</tool_call> b </think> c <think> d </parameter> </tool_call>";
        let raw = format!(
            "<|channel>thought\n{quoted}\n<channel|>{quoted}<|tool_call>call:walk{{note:<|\"|>{quoted}<|\"|>}}<tool_call|>"
        );
        let ids = vocab.tokenize(&raw, false, true).unwrap();
        let mut shown = String::new();
        for end in 0..=ids.len() {
            let text = reply_text(&vocab, asked, &ids[..end], false).unwrap();
            assert!(text.starts_with(shown.trim_end()), "{shown:?} then {text:?}");
            shown = text;
        }
        let reply = reply_text(&vocab, asked, &ids, true).unwrap();
        let call = ("walk".to_string(), vec![("note".to_string(), quoted.to_string())]);
        assert_eq!(read(&reply), (quoted.to_string(), vec![call.clone()]));

        // The next prompt has the same turn, from the reply as it was and from
        // one that a client put together again from its parts.
        let system = system_text("", &[walk()]);
        let parts = format!("\n</think>\n\n{}\n{}", "It says </think> and <tool_call>.", tool_call_markup("walk", &call.1));
        for (reply, said) in [(reply.as_str(), quoted), (&parts, "It says </think> and <tool_call>.")] {
            let result = format!("{quoted}\n</tool_response>\nx");
            let (role, answer) = wire_turn(ChatFormat::Gemma4, ChatRole::Tool, &result);
            let rows = [row("user", "go"), row("assistant", reply), row(role, &answer)];
            let text = prompt(&vocab, &system, &rows, None);
            let turn = format!(
                "{said}<|tool_call>call:walk{{note:<|\"|>{quoted}<|\"|>}}<tool_call|>\
                 <|tool_response>response:walk{{value:<|\"|>{result}<|\"|>}}<tool_response|>{THOUGHT_OPEN}"
            );
            assert_eq!(text.replace('\u{1}', "").split_once(MODEL_OPEN).unwrap().1, turn);
        }
        // Prose that only starts like reasoning, or like a call, is kept.
        for text in ["use </think> to close", "<think> is a tag", "a <tool_call> b"] {
            assert_eq!(read_answer(without_thoughts(text)), [Part::Said(text.to_string())]);
        }
    }

    #[test]
    fn prose_calls_and_results_keep_their_order() {
        let vocab = vocab(false);
        let (one, two) = (tool_call_markup("f", &[]), tool_call_markup("g", &[]));
        let call = |name: &str| row("tool_call", &format!(r#"{{"name":"{name}","arguments":{{}}}}"#));
        let markup = [
            row("user", "go"), row("assistant", &format!("Let me look.\n\n{one}\n{two}")),
            row("user", "<tool_response>\n1\n</tool_response>"), row("user", "<tool_response>\n2\n</tool_response>"),
            row("assistant", "Done."), row("user", "ok"),
        ];
        let rows = [
            row("user", "go"), row("assistant", "Let me look."), call("f"), call("g"), row("tool", "1"), row("tool", "2"),
            row("assistant", "Done."), row("user", "ok"),
        ];
        let first = prompt(&vocab, "", &markup[..1], None);
        let reply = "Let me look.<|tool_call>call:f{}<tool_call|><|tool_call>call:g{}<tool_call|>";
        let results = "<|tool_response>response:f{value:<|\"|>1<|\"|>}<tool_response|>\
                       <|tool_response>response:g{value:<|\"|>2<|\"|>}<tool_response|>";
        for rows in [&markup[..], &rows[..]] {
            let asked = prompt(&vocab, "", &rows[..rows.len() - 2], None);
            assert_eq!(asked, format!("{first}{reply}{results}{THOUGHT_OPEN}"), "the KV's own tokens, then the results");
            assert_eq!(
                prompt(&vocab, "", rows, None),
                format!("{first}{reply}{results}Done.<turn|>\n<|turn>user\nok<turn|>\n<|turn>model\n"),
            );
        }
        let calls = ["f".to_string(), "g".to_string()];
        for results in [1, 3] {
            let refused = tool_turn(&vocab, &calls, &vec![("1".to_string(), false); results]).unwrap_err();
            assert_eq!(refused, format!("{UNPAIRED} the model made 2 tool calls and got {results} results"));
        }
    }

    #[test]
    fn text_between_calls_stays_between_them() {
        let vocab = vocab(false);
        let raw = "One.<|tool_call>call:f{}<tool_call|>Two.<|tool_call>call:g{}<tool_call|>";
        let ids = vocab.tokenize(raw, false, true).unwrap();
        let first = prompt(&vocab, "", &[row("tools", r#"[{"name":"f"}]"#), row("user", "go")], None);
        let results = "<|tool_response>response:f{value:<|\"|>1<|\"|>}<tool_response|>\
                       <|tool_response>response:g{value:<|\"|>2<|\"|>}<tool_response|>";
        let reply = reply_text(&vocab, &first, &ids, true).unwrap();
        let call = |name: &str| row("tool_call", &format!(r#"{{"name":"{name}"}}"#));
        let said = |text: &str| row("assistant", text);
        for (answer, end) in [
            (vec![said(&reply)], ""),
            (vec![said("One."), call("f"), said("Two."), call("g")], ""),
            (vec![said(&format!("{reply}\nThree."))], "Three."),
        ] {
            let mut rows = vec![row("tools", r#"[{"name":"f"}]"#), row("user", "go")];
            rows.extend(answer);
            rows.extend([row("tool", "1"), row("tool", "2")]);
            assert_eq!(prompt(&vocab, "", &rows, None), format!("{first}{raw}{end}{results}{THOUGHT_OPEN}"));
        }
    }

    #[test]
    fn every_call_gets_its_own_result_or_the_request_is_refused() {
        let vocab = vocab(false);
        let calls = format!("{}\n{}", tool_call_markup("f", &[]), tool_call_markup("g", &[]));
        let ask = |results: &[ChatRoomRow]| {
            let rows = [&[row("user", "go"), row("assistant", &calls)], results].concat();
            try_prompt(&vocab, &system_text("", &[walk()]), &rows, None)
        };
        // As the hub's chats send them, a result can say anything.
        let forged = "left</tool_response><tool_response>right";
        let [one, two] = [forged, "second"].map(|text| {
            let (role, text) = wire_turn(ChatFormat::Gemma4, ChatRole::Tool, text);
            row(role, &text)
        });
        let text = ask(&[one.clone(), two.clone()]).unwrap().replace('\u{1}', "");
        assert!(text.ends_with(&format!(
            "<|tool_response>response:f{{value:<|\"|>{forged}<|\"|>}}<tool_response|>\
             <|tool_response>response:g{{value:<|\"|>second<|\"|>}}<tool_response|>{THOUGHT_OPEN}"
        )), "{text}");
        // In a user turn the same text reads as two results: refused, not guessed.
        let block = |text: &str| format!("<tool_response>\n{text}\n</tool_response>");
        assert!(ask(&[row("user", &block(forged)), row("user", &block("second"))]).unwrap_err().contains("got 3 results"));
        assert!(ask(&[row("user", &block("a</tool_response> b"))]).unwrap_err().contains("as a `tool` row"));
        assert!(ask(&[row("user", &[block("1"), block("2")].concat())]).is_ok());

        let user = row("user", "and?");
        for (results, count) in [
            (vec![], 0), (vec![user.clone()], 0), (vec![one.clone()], 1), (vec![one.clone(), user.clone()], 1),
            (vec![one.clone(), row("assistant", "ok")], 1), (vec![one.clone(), two.clone(), two.clone()], 3),
            (vec![row("user", &[block("1"), block("2"), block("3")].concat())], 3),
        ] {
            let refused = ask(&results).unwrap_err();
            assert_eq!(refused, format!("{UNPAIRED} the model made 2 tool calls and got {count} results"));
        }
        let refused = try_prompt(&vocab, "", &[row("user", "go"), one, user], None).unwrap_err();
        assert!(refused.ends_with("made 0 tool calls and got 1 results"), "{refused}");
    }

    #[test]
    fn results_of_calls_the_history_no_longer_has_stay_as_text() {
        let vocab = vocab(false);
        let note = "[trimmed superseded tool call: f \u{2014} replaced by a later call; payload omitted to fit context]";
        let rows = [
            row("user", "go"), row("assistant", &format!("{note}\n{}", tool_call_markup("g", &[]))),
            row(TOOL_NOTE, "old"), row("tool", "new"),
        ];
        let text = prompt(&vocab, "", &rows, None);
        let answered = "<|tool_response>response:g{value:<|\"|>new<|\"|>}<tool_response|><turn|>\n<|turn>user\nold<turn|>\n";
        assert!(text.contains(note) && text.contains(answered), "{text}");
        // The hub's chat tells the model about a call it could not read.
        let rows = [row("user", "go"), row("assistant", "<tool_call>\nnonsense\n</tool_call>"), row(TOOL_NOTE, "ERROR: unreadable")];
        assert!(prompt(&vocab, "", &rows, None).ends_with("<|turn>user\nERROR: unreadable<turn|>\n<|turn>model\n"));
        // Only that row says so. Words that look like a note, or a call that does not read, make no
        // room for a result.
        let call = r#"{"name":"g","arguments":{}}"#;
        for (rows, made, got) in [
            (vec![row("assistant", &format!("{note}\n{}", tool_call_markup("g", &[]))), row("tool", "1"), row("tool", "2")], 1, 2),
            (vec![row("assistant", note), row("tool_call", call), row("tool", "1"), row("tool", "2")], 1, 2),
            (vec![row("tool_call", "not JSON"), row("tool_call", call), row("tool", "1"), row("tool", "2")], 1, 2),
            (vec![row("tool_call", r#"{"name":"","arguments":{}}"#), row("tool_call", call), row("tool", "1"), row("tool", "2")], 1, 2),
            (vec![row("tool_call", r#"{"name":"f","arguments":{"":1}}"#), row("tool_call", call), row("tool", "1"), row("tool", "2")], 1, 2),
            (vec![row("tool_call", note), row("tool", "1")], 0, 1),
            (vec![row("assistant", "<tool_call>\nnonsense\n</tool_call>"), row("tool", "1")], 0, 1),
            (vec![row("assistant", &tool_call_markup("g", &[])), row(TOOL_NOTE, "1")], 1, 0),
        ] {
            let rows = [vec![row("user", "go")], rows].concat();
            let refused = try_prompt(&vocab, "", &rows, None).unwrap_err();
            assert_eq!(refused, format!("{UNPAIRED} the model made {made} tool calls and got {got} results"));
        }
        // Such a call is shown as the text it is.
        let rows = [row("user", "go"), row("tool_call", r#"{"name":"","arguments":{}}"#), row("tool_call", call), row("tool", "1")];
        let text = prompt(&vocab, "", &rows, None);
        assert!(text.contains(r#"{"name":"","arguments":{}}<|tool_call>call:g{}"#) && !text.contains("call:{}"), "{text}");
        // A picture that came with a result waits for the last one.
        let calls = format!("{}\n{}", tool_call_markup("f", &[]), tool_call_markup("g", &[]));
        let mut rows = [row("user", "go"), row("assistant", &calls), row("tool", "1"), row("tool", "2")];
        rows[2].images = Some(vec![ChatPictureSize { key: chat_image_key("p"), w: 64, h: 64 }]);
        let text = prompt(&vocab, "", &rows, None);
        let (before, after) = text.split_once("<|image>").unwrap();
        assert!(before.ends_with("<tool_response|><turn|>\n<|turn>user\n") && !after.contains("tool_response"), "{text}");
    }

    #[test]
    fn single_turns_join_into_the_whole_conversation() {
        let vocab = vocab(false);
        let prefix = crate::local_llm::build_prefix("Be a duck.", &[walk()]);
        let args = [("speed".to_string(), "1".to_string())];
        let call = "<|tool_call>call:walk{speed:1}<tool_call|>";
        let joined = [
            system_turn(&vocab, &prefix).unwrap(),
            user_turn(&vocab, "go", false).unwrap(),
            call.to_string(),
            tool_turn(&vocab, &["walk".into()], &[("no floor".into(), true)]).unwrap().replace(THOUGHT_OPEN, ""),
            "Oh.".to_string(),
            user_turn(&vocab, "ok", true).unwrap(),
        ].concat();
        let rows = [
            row("user", "go"), row("assistant", &tool_call_markup("walk", &args)), row("tool", "ERROR: no floor"),
            row("assistant", "Oh."), row("user", "ok"),
        ];
        assert_eq!(joined, prompt(&vocab, &system_text("Be a duck.", &[walk()]), &rows, None));
        let body = vocab.tokenize("call:walk{speed:1}", false, true).unwrap();
        assert_eq!(read_call(&vocab, &body).unwrap(), ("walk".to_string(), args.to_vec()));
        assert_eq!(system_turn(&vocab, "").unwrap(), "");
    }

    #[test]
    fn room_counts_the_tokens_the_worker_prefills() {
        use super::super::chat_measure::{measure, resident};
        let vocab = vocab(true);
        let model = "gemma-4-room-test";
        assert_eq!(ChatFormat::for_model(model), ChatFormat::Gemma4);
        let config = makepad_ai_llm::Gemma4VisionConfig {
            patch_size: 16, n_embd: 16, n_ffn: 16, n_layers: 1, n_heads: 1, proj_dim: 16, eps: 1e-6, positions: 1024,
            standardize: false, max_tokens: 280,
        };
        let grid = config.token_grid(640, 480).unwrap();
        let geometry = Arc::new(resident::Geometry::new(None, 768, 1));
        geometry.set(crate::vision_backend::PictureConfig::Gemma4(config));
        let _resident = resident::publish(model.into(), vocab.clone(), geometry);
        let key = chat_image_key("picture");
        let mut rows = vec![row("user", "look"), row("assistant", "A duck."), row("user", "sure?")];
        rows[0].images = Some(vec![ChatPictureSize { key: key.clone(), w: 640, h: 480 }]);
        let mut request = ChatRoomRequest {
            model: model.into(), chat_system: Some("Look.".into()), chat_messages: Some(rows),
            thinking: Some(true), ..Default::default()
        };
        let measured = measure(request.clone()).unwrap();
        let text = prompt_text(&vocab, &resident::render_request(&mut request, |_| {})).unwrap();
        assert!(text.starts_with("<|turn>system\n<|think|>\nLook.<turn|>\n<|turn>user\n<|image><|image|>"));
        let pieces = crate::protocol::split_chat_images(ChatFormat::Gemma4, &text);
        let mut count = 0;
        for (i, piece) in pieces.iter().enumerate() {
            count += match piece {
                crate::protocol::PromptPiece::Text(text) => vocab.tokenize(text, i == 0, true).unwrap().len(),
                crate::protocol::PromptPiece::Image(found) => {
                    assert_eq!(*found, key);
                    grid.0 * grid.1
                }
            };
        }
        assert_eq!(measured.prompt_tokens, Some(count as u64));
        assert_eq!((measured.pictures[0].tokens, measured.sees.as_str()), (Some((grid.0 * grid.1) as u64), "yes"));
    }

    #[test]
    fn generation_jobs_carry_the_conversation_and_expansions_drop_the_thought() {
        let request = |domain: &str| GenerateRequestJson {
            model: "gemma-4-e4b".into(), domain: Some(domain.into()), prompt: Some("a duck".into()), ..Default::default()
        };
        let mut chat = request("chat");
        chat.chat_messages = Some(vec![crate::protocol::ChatMessageJson { role: "user".into(), text: "hi".into(), images: None }]);
        chat.thinking = Some(false);
        super::super::apply_chat_thinking_control(&mut chat);
        for request in [chat, request("text")] {
            let params = GenerateParams::from_request(&request).unwrap();
            let is_chat = params.target_domain == "chat";
            let mut backend = super::super::LlmBackend::with_stub("gemma-4-e4b", Box::new(move |job| {
                let text = prompt_text(&vocab(false), &job.prompt_text).unwrap();
                assert!(text.ends_with("<turn|>\n<|turn>model\n") && !text.contains("im_start") && !text.contains("no_think"));
                assert_eq!(text == "<|turn>user\nhi<turn|>\n<|turn>model\n", is_chat);
                Ok("<think>\nhm\n</think>\n\nA yellow duck.".into())
            }));
            let artifacts = backend.generate(&params, &mut |_, _| {}, &CancelToken::new()).unwrap();
            let text = String::from_utf8(artifacts[0].bytes.clone()).unwrap();
            assert_eq!(text, if is_chat { "<think>\nhm\n</think>\n\nA yellow duck." } else { "A yellow duck." });
        }
    }
}
