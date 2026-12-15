use vox_core::agent::recap::resolve;
fn main() {
    let (input, raw) = serde_json::from_reader(std::io::stdin()).unwrap();
    let result = resolve(&input, &raw, "gemini-3.1-flash-lite").unwrap();
    serde_json::to_writer(std::io::stdout(), &result).unwrap();
}
