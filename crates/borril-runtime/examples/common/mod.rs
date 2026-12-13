pub fn tool_description(key: &str) -> &'static str {
    let heading = format!("\n## {key}\n");
    include_str!("../tool-descriptions.md")
        .split_once(&heading)
        .unwrap_or_else(|| panic!("missing tool description for {key}"))
        .1
        .split("\n## ")
        .next()
        .unwrap()
        .trim()
}
