use crate::util::{Res, fail};

pub const MACOS_IMAGE_ENV: &str = "SUPERTREE_MACOS_IMAGE";
pub const ASIF_IMAGE_FILE: &str = "image.asif";
pub const SPARSE_IMAGE_FILE: &str = "image.sparseimage";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacosImageFormat {
    Asif,
    Sparse,
}

impl MacosImageFormat {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Asif => ASIF_IMAGE_FILE,
            Self::Sparse => SPARSE_IMAGE_FILE,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Asif => "asif",
            Self::Sparse => "sparseimage",
        }
    }
}

pub fn parse_image_request(value: Option<&str>) -> Res<Option<MacosImageFormat>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.len() > 4096 {
        return fail(format!("{MACOS_IMAGE_ENV} value is too long"));
    }
    let trimmed = raw.trim();
    assert!(trimmed.len() <= raw.len());
    let normalized = trimmed.to_ascii_lowercase();
    match normalized.as_str() {
        "" | "auto" => Ok(None),
        "asif" => Ok(Some(MacosImageFormat::Asif)),
        "sparse" => Ok(Some(MacosImageFormat::Sparse)),
        _ => fail(format!(
            "invalid {MACOS_IMAGE_ENV} value `{trimmed}`; expected auto, asif, or sparse"
        )),
    }
}

pub fn help_mentions_asif(help: &str) -> bool {
    assert!(help.len() <= 8 * 1024 * 1024);
    help.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token.eq_ignore_ascii_case("asif"))
}

pub fn select_image_format(
    requested: Option<MacosImageFormat>,
    asif_supported: bool,
) -> MacosImageFormat {
    match requested {
        Some(MacosImageFormat::Sparse) => MacosImageFormat::Sparse,
        Some(MacosImageFormat::Asif) => {
            if asif_supported {
                MacosImageFormat::Asif
            } else {
                MacosImageFormat::Sparse
            }
        }
        None => {
            if asif_supported {
                MacosImageFormat::Asif
            } else {
                MacosImageFormat::Sparse
            }
        }
    }
}
