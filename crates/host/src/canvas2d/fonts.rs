//! Fonts loaded through `FontFace` and installed fonts resolved by DirectWrite or Fontconfig.

use anyhow::{Context, Result};
use harfrust::ShaperData;
use skrifa::{FontRef, MetadataProvider, Tag, raw::TableProvider};
#[cfg(any(windows, target_os = "linux"))]
use std::path::PathBuf;
use std::{collections::HashMap, sync::Arc};

pub type FaceId = u32;

pub struct Face {
    /// The font file, decompressed from WOFF or WOFF2. A collection keeps all its faces.
    pub data: Arc<Vec<u8>>,
    /// The face's index in a font collection, else 0.
    pub index: u32,
    pub shaper: ShaperData,
    /// The `wght` axis's range, for a variable font.
    pub weight_axis: Option<(f32, f32)>,
    /// Whether the font draws glyphs in color, from COLR or bitmap tables.
    pub color: bool,
    /// Whether the font is a Windows font, which Edge measures through DirectWrite rather than as a web font.
    pub system: bool,
    /// Whether DirectWrite emboldens this Windows face, because its family has no face as bold as asked.
    pub simulated_bold: bool,
}

impl Face {
    pub fn font(&self) -> FontRef<'_> {
        FontRef::from_index(&self.data, self.index).expect("a face parses, as `add` checked")
    }
}

/// Edge's generic families on Windows.
#[cfg(windows)]
fn generic(family: &str) -> Option<&'static str> {
    Some(match family {
        "sans-serif" => "arial",
        "serif" => "times new roman",
        "monospace" => "consolas",
        "cursive" => "comic sans ms",
        "fantasy" => "impact",
        "system-ui" => "segoe ui",
        _ => return None,
    })
}

/// The Windows family Chromium substitutes for a family name Windows lacks.
#[cfg(windows)]
fn alias(family: &str) -> Option<&'static str> {
    Some(match family {
        "helvetica" => "arial",
        "times" => "times new roman",
        "courier" => "courier new",
        _ => return None,
    })
}

/// The family Edge draws with when none of a font's families is available.
#[cfg(not(target_os = "linux"))]
pub const STANDARD: &str = "times new roman";
#[cfg(target_os = "linux")]
pub const STANDARD: &str = "serif";

#[derive(Default)]
pub struct Fonts {
    faces: Vec<Face>,
    #[cfg(any(windows, target_os = "linux"))]
    files: HashMap<PathBuf, Arc<Vec<u8>>>,
    #[cfg(any(windows, target_os = "linux"))]
    installed: HashMap<(PathBuf, u32, bool), FaceId>,
    families: HashMap<(String, u16, bool), Option<FaceId>>,
    fallbacks: HashMap<(char, u16, bool), Option<FaceId>>,
    #[cfg(windows)]
    system: Option<super::dwrite::System>,
    /// For tests of a machine with no installed fonts.
    #[cfg(test)]
    pub none_installed: bool,
}

impl Fonts {
    /// Loads a TrueType, OpenType, WOFF or WOFF2 file.
    pub fn load(&mut self, bytes: &[u8]) -> Result<FaceId> {
        let data = match bytes.get(..4) {
            Some(b"wOFF") => {
                wuff::decompress_woff1(bytes).map_err(|error| anyhow::anyhow!("WOFF: {error:?}"))?
            }
            Some(b"wOF2") => wuff::decompress_woff2(bytes)
                .map_err(|error| anyhow::anyhow!("WOFF2: {error:?}"))?,
            _ => bytes.to_vec(),
        };
        self.add(Arc::new(data), 0, false, false)
    }

    fn add(
        &mut self,
        data: Arc<Vec<u8>>,
        index: u32,
        system: bool,
        simulated_bold: bool,
    ) -> Result<FaceId> {
        let font = FontRef::from_index(&data, index).context("not a font file")?;
        let weight_axis = font
            .axes()
            .iter()
            .find(|axis| axis.tag() == Tag::new(b"wght"))
            .map(|axis| (axis.min_value(), axis.max_value()));
        let color = font.colr().is_ok() || font.cbdt().is_ok() || font.sbix().is_ok();
        let shaper = ShaperData::new(
            &harfrust::FontRef::from_index(&data, index).context("not a font file")?,
        );
        self.faces.push(Face {
            data,
            index,
            shaper,
            weight_axis,
            color,
            system,
            simulated_bold,
        });
        Ok((self.faces.len() - 1) as FaceId)
    }

    pub fn get(&self, id: FaceId) -> &Face {
        &self.faces[id as usize]
    }

    /// The installed face for a family name at this weight and style, loaded on first use.
    pub fn family(&mut self, name: &str, weight: f32, italic: bool) -> Option<FaceId> {
        self.family_cached(&name.to_lowercase(), weight, italic)
    }

    /// The installed face for a generic family keyword.
    pub fn generic(&mut self, name: &str, weight: f32, italic: bool) -> Option<FaceId> {
        #[cfg(windows)]
        let name = generic(name).unwrap_or(name);
        self.family(name, weight, italic)
    }

    fn family_cached(&mut self, name: &str, weight: f32, italic: bool) -> Option<FaceId> {
        let key = (name.to_string(), weight.round() as u16, italic);
        if let Some(id) = self.families.get(&key) {
            return *id;
        }
        #[cfg(test)]
        if self.none_installed {
            return None;
        }
        let found = self.lookup(name, weight, italic);
        #[cfg(windows)]
        let found =
            found.or_else(|| alias(name).and_then(|other| self.lookup(other, weight, italic)));
        self.families.insert(key, found);
        found
    }

    /// The installed face Windows' font fallback picks for a character, loaded on first use.
    pub fn fallback(&mut self, c: char, weight: f32, italic: bool) -> Option<FaceId> {
        let key = (c, weight.round() as u16, italic);
        if let Some(id) = self.fallbacks.get(&key) {
            return *id;
        }
        #[cfg(test)]
        if self.none_installed {
            return None;
        }
        #[cfg(windows)]
        let found = self
            .system()
            .fallback(c, weight, italic)
            .and_then(|found| self.install(found));
        #[cfg(not(windows))]
        let found = None;
        self.fallbacks.insert(key, found);
        found
    }

    #[cfg(windows)]
    fn system(&mut self) -> &super::dwrite::System {
        self.system.get_or_insert_with(super::dwrite::System::new)
    }

    #[cfg(windows)]
    fn lookup(&mut self, family: &str, weight: f32, italic: bool) -> Option<FaceId> {
        let found = self.system().family(family, weight, italic)?;
        self.install(found)
    }

    #[cfg(target_os = "linux")]
    fn lookup(&mut self, family: &str, weight: f32, italic: bool) -> Option<FaceId> {
        let generic = matches!(
            family,
            "serif" | "sans-serif" | "monospace" | "cursive" | "fantasy" | "system-ui"
        );
        let alias = match family {
            "arial" | "helvetica" => Some("sans-serif"),
            "times" | "times new roman" => Some("serif"),
            "courier" | "courier new" => Some("monospace"),
            _ => None,
        };
        let name = family.chars().fold(String::new(), |mut escaped, c| {
            if matches!(c, '\\' | '-' | ',' | ':' | '=') {
                escaped.push('\\');
            }
            escaped.push(c);
            escaped
        });
        let fc_weight = match weight.round() as u32 {
            0..=149 => 0,
            150..=249 => 40,
            250..=349 => 50,
            350..=449 => 80,
            450..=549 => 100,
            550..=649 => 180,
            650..=749 => 200,
            750..=849 => 205,
            _ => 210,
        };
        let slant = if italic { 100 } else { 0 };
        let found = self.fontconfig_match(family, &name, fc_weight, slant, generic);
        found.or_else(|| self.family(alias?, weight, italic))
    }

    #[cfg(target_os = "linux")]
    fn fontconfig_match(
        &mut self,
        family: &str,
        name: &str,
        weight: u32,
        slant: u32,
        generic: bool,
    ) -> Option<FaceId> {
        let output = std::process::Command::new("fc-match")
            .args(["--format", "%{family}\n%{file}\n%{index}", "--"])
            .arg(format!(":family={name}:weight={weight}:slant={slant}"))
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let output = String::from_utf8(output.stdout).ok()?;
        let mut fields = output.lines();
        let matched = fields.next()?;
        let path = PathBuf::from(fields.next()?);
        let index = fields.next()?.parse().ok()?;
        let matches = |family: &str| {
            matched
                .split(',')
                .any(|name| name.eq_ignore_ascii_case(family))
        };
        if generic
            || matches(family)
            || Self::fontconfig_substitutes(name, weight, slant)
                .is_some_and(|families| families.split(',').any(matches))
        {
            self.install_fontconfig_file(path, index)
        } else {
            None
        }
    }

    #[cfg(target_os = "linux")]
    fn fontconfig_substitutes(name: &str, weight: u32, slant: u32) -> Option<String> {
        // A second requested family separates preferred aliases from catch-all fallback families.
        const MARKER: &str = "threejsc-fontconfig-family-boundary";
        let output = std::process::Command::new("fc-pattern")
            .args(["--config", "--format", "%{family}", "--"])
            .arg(format!(
                ":family={name},{MARKER}:weight={weight}:slant={slant}"
            ))
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let mut families = String::from_utf8(output.stdout).ok()?;
        families.truncate(families.find(&format!(",{MARKER}"))?);
        Some(families)
    }

    #[cfg(target_os = "linux")]
    fn install_fontconfig_file(&mut self, path: PathBuf, index: u32) -> Option<FaceId> {
        self.install_file(path, index & 0xffff, false, false)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn lookup(&mut self, _family: &str, _weight: f32, _italic: bool) -> Option<FaceId> {
        None
    }

    #[cfg(windows)]
    fn install(&mut self, found: super::dwrite::Found) -> Option<FaceId> {
        self.install_file(found.path, found.index, true, found.simulated_bold)
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn install_file(
        &mut self,
        path: PathBuf,
        index: u32,
        system: bool,
        simulated_bold: bool,
    ) -> Option<FaceId> {
        let key = (path.clone(), index, simulated_bold);
        if let Some(id) = self.installed.get(&key) {
            return Some(*id);
        }
        let data = match self.files.get(&path) {
            Some(data) => data.clone(),
            None => {
                let data = Arc::new(std::fs::read(&path).ok()?);
                self.files.insert(path, data.clone());
                data
            }
        };
        let id = self.add(data, index, system, simulated_bold).ok()?;
        self.installed.insert(key, id);
        Some(id)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn fontconfig_alias_uses_configured_face_without_consuming_missing_families() {
        let matched = std::process::Command::new("fc-match")
            .args([
                "--format",
                "%{file}",
                "--",
                ":family=arial:weight=80:slant=0",
            ])
            .output()
            .unwrap();
        assert!(matched.status.success());
        let path = String::from_utf8(matched.stdout).unwrap();
        let expected = std::fs::read(&path).unwrap();
        let mut fonts = Fonts::default();
        let id = fonts.family("Arial", 400.0, false).unwrap();
        assert!(
            fonts.get(id).data.as_slice() == expected,
            "expected Arial to resolve to {path}"
        );
        assert!(
            fonts
                .family("3js nonexistent test family", 400.0, false)
                .is_none()
        );
    }

    #[test]
    fn fontconfig_named_instance_loads_its_variable_face() {
        let mut fonts = Fonts::default();
        let path = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/canvas2d/fonts/Nunito-wght.ttf"
        ));
        let id = fonts
            .install_fontconfig_file(path, 6 << 16)
            .expect("Fontconfig's bold named instance should load");
        assert_eq!(fonts.get(id).index, 0);
        assert!(fonts.get(id).weight_axis.is_some());
    }
}
