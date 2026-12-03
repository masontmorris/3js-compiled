//! The platform shims that let browser game code run in the host: the JavaScript modules under
//! `packages/three-native/src/platform`, which the host serves as `threejsc:/platform/`, and the ops they
//! call to read files, decode images and persist `localStorage`.

pub mod content_root;
pub mod events;
pub mod gamepads;
pub mod images;
pub mod storage;

use deno_core::{
    FastString, FsModuleLoader, JsBuffer, ModuleLoadOptions, ModuleLoadReferrer,
    ModuleLoadResponse, ModuleLoader, ModuleResolveResponse, ModuleSource, ModuleSourceCode,
    ModuleSpecifier, ModuleType, OpState, RequestedModuleType, ResolutionKind, ToJsBuffer, op2,
    resolve_import, url::Url,
};
use deno_error::JsErrorBox;
use image::{ImageEncoder, codecs::png::PngEncoder};
use serde::Serialize;
use std::{cell::RefCell, collections::HashMap, io::ErrorKind, path::Path, rc::Rc};

use content_root::{ContentRoot, Denied};

/// The module that installs the shims, which the host evaluates before the entry module.
pub const ENTRY: &str = "threejsc:/platform/index.js";

macro_rules! modules {
    ($($name:literal),*) => {
        &[$(($name, include_str!(concat!("../../../../packages/three-native/src/platform/", $name)))),*]
    };
}
const MODULES: &[(&str, &str)] = modules!(
    "index.js",
    "events.js",
    "dom.js",
    "dom-markup.js",
    "html-entry.js",
    "dom-methods.js",
    "css-values.js",
    "overlay-layout.js",
    "overlay-paint.js",
    "overlay-scroll.js",
    "gamepad.js",
    "storage.js",
    "images.js",
    "abort.js",
    "window.js",
    "media.js",
    "navigation.js",
    "geometry.js",
    "observers.js",
    "errors.js",
    "audio.js",
    "xhr.js",
    "canvas2d.js",
    "canvas-path.js",
    "webgpu.js",
    "workers.js",
    "worker_scope.js"
);

/// Loads the platform modules from the host binary and every other module from the file system.
pub struct Loader {
    root: ContentRoot,
    inline: RefCell<HashMap<ModuleSpecifier, String>>,
}

impl Loader {
    pub fn new(root: ContentRoot) -> Self {
        Self {
            root,
            inline: RefCell::new(HashMap::new()),
        }
    }
}

pub struct HtmlEntry {
    pub source: ModuleSpecifier,
    pub loader: Rc<Loader>,
}

#[op2]
#[serde]
fn op_register_html_modules(
    state: &mut OpState,
    #[serde] scripts: Vec<String>,
) -> Result<Vec<String>, JsErrorBox> {
    let HtmlEntry { source, loader } = state
        .try_take::<HtmlEntry>()
        .ok_or_else(|| JsErrorBox::type_error("There is no HTML entry to register scripts for"))?;
    let mut inline = loader.inline.borrow_mut();
    Ok(scripts
        .into_iter()
        .enumerate()
        .map(|(index, code)| {
            let mut specifier = source.clone();
            specifier.set_fragment(Some(&format!("threejsc-inline-{index}")));
            let url = specifier.to_string();
            inline.insert(specifier, code);
            url
        })
        .collect())
}

impl ModuleLoader for Loader {
    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> ModuleResolveResponse {
        resolve_import(specifier, referrer).map_err(JsErrorBox::from_err)
    }

    fn load(
        &self,
        specifier: &ModuleSpecifier,
        referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        match specifier.scheme() {
            "file" => {
                if options.requested_module_type == RequestedModuleType::None
                    && let Some(code) = self.inline.borrow().get(specifier)
                {
                    return ModuleLoadResponse::Sync(Ok(ModuleSource::new(
                        ModuleType::JavaScript,
                        ModuleSourceCode::String(code.clone().into()),
                        specifier,
                        None,
                    )));
                }
                let specifier = specifier.clone();
                let root = self.root.clone();
                return ModuleLoadResponse::Async(Box::pin(async move {
                    load_file_module(&root, &specifier, options.requested_module_type)
                }));
            }
            "threejsc" => {}
            _ => return FsModuleLoader.load(specifier, referrer, options),
        }
        let code = match specifier.path() {
            "/commands.js" => Some(include_str!(
                "../../../../packages/three-native/src/commands.js"
            )),
            path => path.strip_prefix("/platform/").and_then(|name| {
                MODULES
                    .iter()
                    .find(|(module, _)| *module == name)
                    .map(|(_, code)| *code)
            }),
        };
        ModuleLoadResponse::Sync(
            code.map(|code| {
                ModuleSource::new(
                    ModuleType::JavaScript,
                    ModuleSourceCode::String(FastString::from_static(code)),
                    specifier,
                    None,
                )
            })
            .ok_or_else(|| JsErrorBox::type_error(format!("No platform module {specifier}"))),
        )
    }
}

fn load_file_module(
    root: &ContentRoot,
    specifier: &ModuleSpecifier,
    requested: RequestedModuleType,
) -> Result<ModuleSource, JsErrorBox> {
    let path = specifier
        .to_file_path()
        .map_err(|()| JsErrorBox::type_error(format!("Invalid local module URL: {specifier}")))?;
    let canonical = root
        .check(&path)
        .map_err(|error| JsErrorBox::type_error(format!("Cannot load {specifier}: {error}")))?;
    let module_type = match path.extension().map(|ext| ext.to_ascii_lowercase()) {
        Some(ext) if ext == "json" => ModuleType::Json,
        Some(ext) if ext == "wasm" => ModuleType::Wasm,
        Some(_) => match &requested {
            RequestedModuleType::Other(ty) => ModuleType::Other(ty.clone()),
            RequestedModuleType::Text => ModuleType::Text,
            RequestedModuleType::Bytes => ModuleType::Bytes,
            _ => ModuleType::JavaScript,
        },
        None => ModuleType::JavaScript,
    };
    if requested == RequestedModuleType::Json && module_type != ModuleType::Json {
        return Err(JsErrorBox::type_error(format!(
            "Expected a JSON module, but identified a {module_type} module.\n  Specifier: {specifier}"
        )));
    }
    if module_type == ModuleType::Json && requested != RequestedModuleType::Json {
        return Err(JsErrorBox::generic(
            "Attempted to load JSON module without specifying \"type\": \"json\" attribute in the import statement.",
        ));
    }
    let code = std::fs::read(canonical)
        .map_err(|error| JsErrorBox::generic(format!("Cannot load {specifier}: {error}")))?;
    Ok(ModuleSource::new(
        module_type,
        ModuleSourceCode::Bytes(code.into_boxed_slice().into()),
        specifier,
        None,
    ))
}

#[derive(Serialize)]
struct Decoded {
    width: u32,
    height: u32,
    data: ToJsBuffer,
}

#[op2]
#[buffer]
fn op_image_encode_png(
    width: u32,
    height: u32,
    #[buffer] pixels: &[u8],
) -> Result<Vec<u8>, JsErrorBox> {
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) != (pixels.len() / 4) as u64
        || !pixels.len().is_multiple_of(4)
    {
        return Err(JsErrorBox::type_error(
            "canvas pixels do not match its size",
        ));
    }
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(pixels, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|error| JsErrorBox::generic(error.to_string()))?;
    Ok(bytes)
}

/// Decodes a PNG, JPEG or WebP image to straight-alpha RGBA8 on the blocking pool, converting its declared color
/// space to sRGB when `convert` is set.
#[op2]
#[serde]
async fn op_image_decode(#[buffer] bytes: JsBuffer, convert: bool) -> Result<Decoded, JsErrorBox> {
    let colors = if convert {
        images::Colors::Convert
    } else {
        images::Colors::Keep
    };
    let pixels = tokio::task::spawn_blocking(move || images::decode(&bytes, colors))
        .await
        .map_err(|error| JsErrorBox::generic(error.to_string()))?
        .map_err(|error| JsErrorBox::generic(error.to_string()))?;
    Ok(Decoded {
        width: pixels.width,
        height: pixels.height,
        data: pixels.data.into(),
    })
}

/// Reads a file on the blocking pool, or answers `null` when it does not exist.
#[op2]
#[serde]
async fn op_read_file(
    state: Rc<RefCell<OpState>>,
    #[string] path: String,
) -> Result<Option<ToJsBuffer>, JsErrorBox> {
    let root = state.borrow().borrow::<ContentRoot>().clone();
    match tokio::task::spawn_blocking(move || {
        std::fs::read(root.check(Path::new(&path))?).map_err(Denied::Io)
    })
    .await
    {
        Ok(Ok(bytes)) => Ok(Some(bytes.into())),
        Ok(Err(Denied::Io(error))) if error.kind() == ErrorKind::NotFound => Ok(None),
        Ok(Err(error)) => Err(JsErrorBox::type_error(error.to_string())),
        Err(error) => Err(JsErrorBox::generic(error.to_string())),
    }
}

/// The store that holds a game's cookies, as one JSON array under the key `cookies`.
pub struct Cookies(pub Rc<storage::Store>);

#[op2(fast)]
fn op_cookies_save(state: &mut OpState, #[string] cookies: String) {
    if let Some(Cookies(store)) = state.try_borrow::<Cookies>() {
        store.change(storage::Change::Set("cookies".into(), cookies));
    }
}

/// Fills `bytes` from the operating system's random source.
#[op2(fast)]
fn op_random_fill(#[buffer] bytes: &mut [u8]) -> Result<(), JsErrorBox> {
    getrandom::fill(bytes).map_err(|error| JsErrorBox::generic(error.to_string()))
}

/// Opens an http or https URL in the default browser.
#[op2(fast)]
fn op_open_url(#[string] url: &str) -> Result<(), JsErrorBox> {
    let url = browser_url(url)?;
    sdl3::url::open_url(url.as_str()).map_err(|error| JsErrorBox::generic(error.to_string()))
}

fn browser_url(input: &str) -> Result<Url, JsErrorBox> {
    Url::parse(input)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some_and(|host| !host.is_empty())
        })
        .ok_or_else(|| JsErrorBox::type_error("not an http or https URL with a host"))
}

fn change(state: &OpState, change: storage::Change) {
    if let Some(store) = state.try_borrow::<Rc<storage::Store>>() {
        store.change(change);
    }
}
#[op2(fast)]
fn op_storage_set(state: &mut OpState, #[string] key: String, #[string] value: String) {
    change(state, storage::Change::Set(key, value));
}
#[op2(fast)]
fn op_storage_remove(state: &mut OpState, #[string] key: String) {
    change(state, storage::Change::Remove(key));
}
#[op2(fast)]
fn op_storage_clear(state: &mut OpState) {
    change(state, storage::Change::Clear);
}

deno_core::extension!(
    platform_ext,
    ops = [
        op_image_decode,
        op_image_encode_png,
        op_read_file,
        op_register_html_modules,
        op_storage_set,
        op_storage_remove,
        op_storage_clear,
        op_cookies_save,
        op_random_fill,
        op_open_url
    ]
);
pub use platform_ext as extension;

#[cfg(test)]
mod tests {
    use super::browser_url;

    #[test]
    fn browser_launch_only_accepts_parsed_web_urls() {
        assert_eq!(
            browser_url("HTTPS://Example.COM/a b").unwrap().as_str(),
            "https://example.com/a%20b"
        );
        assert!(browser_url("http://localhost:8080/").is_ok());
        for url in [
            "",
            "/relative",
            "https://",
            "http://?",
            "https://exa mple.com/",
            "file:///tmp/test",
            "javascript:alert(1)",
            "data:text/plain,hello",
        ] {
            assert!(browser_url(url).is_err(), "{url}");
        }
    }
}
