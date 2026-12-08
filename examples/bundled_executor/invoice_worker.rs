//! A static worker for the offline demo.

fn main() -> std::io::Result<()> {
    assert!(std::env::args().nth(1).is_some(), "expected JSON arguments");
    assert!(!std::path::Path::new("/workspace").exists());
    assert!(!std::path::Path::new("/inputs/other").exists());
    assert!(!std::path::Path::new("/scratch").exists());
    assert!(std::fs::write("/inputs/invoice", "cannot overwrite").is_err());
    print!("{}", std::fs::read_to_string("/inputs/invoice")?);
    Ok(())
}
