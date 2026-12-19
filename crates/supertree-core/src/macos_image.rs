use crate::util::Res;
pub const MACOS_IMAGE_ENV: &str = "SUPERTREE_MACOS_IMAGE";
pub const ASIF_IMAGE_FILE: &str = "image.asif";
pub const SPARSE_IMAGE_FILE: &str = "image.sparseimage";
#[rustfmt::skip]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacosImageFormat { Asif, Sparse }
#[rustfmt::skip]
impl MacosImageFormat {
    pub fn file_name(self) -> &'static str { [ASIF_IMAGE_FILE, SPARSE_IMAGE_FILE][self as usize] }
    pub fn label(self) -> &'static str { ["asif", "sparseimage"][self as usize] }
}
#[rustfmt::skip]
pub fn parse_image_request(value: Option<&str>) -> Res<Option<MacosImageFormat>> {
    let Some(raw) = value else { return Ok(None); };
    crate::ensure!(raw.len() <= 4096, "{MACOS_IMAGE_ENV} value is too long");
    let trimmed = raw.trim(); assert!(trimmed.len() <= raw.len());
    match trimmed.to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(None), "asif" => Ok(Some(MacosImageFormat::Asif)),
        "sparse" => Ok(Some(MacosImageFormat::Sparse)),
        _ => Err(format!("invalid {MACOS_IMAGE_ENV} value `{trimmed}`; expected auto, asif, or sparse")),
    }
}
#[rustfmt::skip]
pub fn help_mentions_asif(help: &str) -> bool {
    assert!(help.len() <= 8 * 1024 * 1024);
    help.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| t.eq_ignore_ascii_case("asif"))
}
#[rustfmt::skip]
pub fn select_image_format(req: Option<MacosImageFormat>, asif: bool) -> MacosImageFormat {
    if req == Some(MacosImageFormat::Sparse) || !asif { MacosImageFormat::Sparse } else { MacosImageFormat::Asif }
}
