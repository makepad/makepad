pub(crate) fn version() -> Option<String> {
    let exe = std::env::current_exe().unwrap_or_default();
    let dist = makepad_cef_locate::find_distribution(&exe).ok()?;
    let header = std::fs::read_to_string(dist.join("include/cef_version.h")).ok()?;
    header.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == "#define" && fields.next()? == "CEF_VERSION").then(|| {
            fields
                .next()
                .map(|value| value.trim_matches('"').to_owned())
        })?
    })
}
