//! One request to a running app's endpoint: the part of the inspect client the compiler's own
//! hang diagnosis uses too (the rest is relax-inspect's client).

pub use makepad_remote::discovery::App;

/// Sends one request; `each` gets every answer line but the end line (false: stop reading).
/// Ok(true) when the answer had an error line.
pub fn ask(app: &App, line: &str, each: &mut dyn FnMut(&str) -> bool) -> std::io::Result<bool> {
    let to_io = |e: makepad_remote::link::Error| std::io::Error::other(e.to_string());
    if let Some(why) = app.unreachable() {
        return Err(std::io::Error::other(why));
    }
    let client = makepad_remote::Client::connect(&app.socket).map_err(to_io)?;
    // the commands that are images (`grab`, `gseq`, `gq`) are answered client side from the
    // `frames` service, like `makepad-remote app` does: the same library function, in the printed
    // form (a tool result's pictures as files)
    makepad_remote::app::run_line_printed(&client, line, each).map_err(to_io)
}
