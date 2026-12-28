//! Loading linked and library Plugins, their descriptors, and standalone
//! registration. A loaded [`Plugin`] can serve several Hosts.

use std::collections::BTreeSet;
use std::env::consts::DLL_EXTENSION;
use std::ffi::{OsStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, io, mem, ptr};

pub use host_resources::HostResources;
use runvil_plugin::{PackDescriptor, PackRegistry};
use runvil_plugin_sys::{
    PluginEntry, RV_API_MAJOR, RV_API_MINOR, RV_MAX_LINE, RV_MAX_NAME, RV_MAX_TOOL_TEXT, RV_OK,
    RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD, RvCall, RvHost, RvLoadArgs, RvPackInfo, RvPluginInfo,
    RvStatus, RvVerb,
};
use runvil_types::{Error, ErrorCode, ErrorFact, PackId};

use crate::call::Slots;
use crate::session::{self, Field, RESERVED, Session, Shape, answer, field, shape, size_field};

#[cfg(test)]
#[path = "plugin-tests.rs"]
mod tests;

#[cfg(test)]
#[path = "plugin-tests-load.rs"]
mod load_tests;

#[cfg(test)]
#[path = "plugin-tests-host.rs"]
mod host_tests;

/// The `RvHost` table every call hands the Plugin.
pub(crate) static HOST: RvHost = RvHost {
    size: size_field::<RvHost>(),
    api_major: RV_API_MAJOR,
    api_minor: RV_API_MINOR,
    reserved: 0,
};

/// The bound on one name segment, in bytes.
pub(crate) const MAX_SEGMENT: usize = 64;

/// The one symbol a library Plugin exports.
const ENTRY_POINT: &[u8] = b"runvil_plugin\0";

const PLUGIN_INFO: Shape = shape!("describe_plugin", "info", "RvPluginInfo");
const NAME: Field = field!("the name", 64, RV_MAX_NAME);
const VERSION: Field = field!("the version", 64, RV_MAX_NAME);

const PACK_INFO: Shape = shape!("insert_pack", "info", "RvPackInfo");
/// Two segments of 64 bytes and the `/` between them.
const PACK_NAME: Field = field!("the Pack's name", 129, 2 * RV_MAX_NAME + 1);
const PACK_DESCRIPTION: Field = field!("the Pack's description", 1024, RV_MAX_LINE);
const PACK_LUA_PRELUDE: Field = field!("the Pack's Lua prelude", 65536, RV_MAX_TOOL_TEXT);

/// An `RvCall` that sends `verb` to the Plugin instance `plugin`, with the
/// loader's `RvHost` table, `"{}"` resources, and nothing else set.
pub(crate) fn new_call(verb: RvVerb, plugin: *mut c_void) -> RvCall {
    RvCall {
        size: size_field::<RvCall>(),
        verb,
        host: &raw const HOST,
        plugin,
        pack_run: ptr::null_mut(),
        args: ptr::null(),
        tool_call: ptr::null_mut(),
        plugin_host: ptr::null_mut(),
        plugin_run: ptr::null_mut(),
        resources: session::rv_str("{}"),
    }
}

/// A zeroed retired `RvStr` slot (`ptr = NULL, len = 0`).
pub(crate) const fn zero_str() -> runvil_plugin_sys::RvStr {
    runvil_plugin_sys::RvStr {
        ptr: ptr::null(),
        len: 0,
    }
}

/// Reads `resources` once before invoking a Plugin, turning a panicking
/// reader into a `ToolOther` error without quoting any resource value.
/// Read `resources` into a JSON object snapshot, catching panicking readers
/// without quoting resource values.
///
/// # Errors
/// Returns [`ErrorCode::ToolOther`] if a reader fails or panics.
pub fn read_resources(resources: &HostResources) -> Result<String, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        host_resources::resource_text(resources)
    }))
    .map_err(|_| Error::from_text(ErrorCode::ToolOther, "Host resource reader panicked"))
}

/// Whether `name` is one name segment: a Pack id segment of at most 64
/// bytes.
pub(crate) fn is_segment(name: &str) -> bool {
    name.len() <= MAX_SEGMENT && PackId::parse(name).is_ok()
}

/// Records the Plugin's description once, validated; returns RV_OK or
/// RV_ERR_MISUSE.
pub(crate) unsafe extern "C" fn describe_plugin(
    ctx: *mut c_void,
    info: *const RvPluginInfo,
) -> RvStatus {
    answer(ctx, RV_PLUGIN_LOAD, |session| {
        if session.described.is_some() {
            return Err("describe_plugin was called twice");
        }
        // SAFETY: the contract makes `info` point at a readable
        // `RvPluginInfo` during this call.
        let info = unsafe { PLUGIN_INFO.read(info) }?;
        if info.reserved != 0 {
            return Err(RESERVED);
        }
        // SAFETY: the contract makes each string valid for its length.
        let name = unsafe { NAME.read(info.name) }?;
        if !is_segment(&name) {
            return Err("the name is not one name segment, such as `acme-url`");
        }
        // SAFETY: as above.
        let version = unsafe { VERSION.read(info.version) }?;
        if version.is_empty() {
            return Err("the version is empty");
        }
        if version.chars().any(char::is_control) {
            return Err("the version has a control character");
        }
        session.described = Some((name, version));
        Ok(RV_OK)
    })
}

/// Records one Pack the Plugin inserts, validated; returns RV_OK or
/// RV_ERR_MISUSE.
pub(crate) unsafe extern "C" fn insert_pack(ctx: *mut c_void, info: *const RvPackInfo) -> RvStatus {
    answer(ctx, RV_PLUGIN_LOAD, |session| {
        // SAFETY: the contract makes `info` point at a readable
        // `RvPackInfo` during this call.
        let info = unsafe { PACK_INFO.read(info) }?;
        if info.reserved != 0 {
            return Err(RESERVED);
        }
        // SAFETY: the contract makes each string valid for its length.
        let name = unsafe { PACK_NAME.read(info.name) }?;
        let two_segments = name
            .split_once('/')
            .is_some_and(|(vendor, id)| is_segment(vendor) && is_segment(id));
        if !two_segments {
            return Err(
                "the Pack's name is not a vendor and a Pack id joined by `/`, such as `acme/url`",
            );
        }
        if session
            .packs
            .iter()
            .any(|(existing, _, _)| *existing == name)
        {
            return Err("two Packs of one Plugin share a name");
        }
        // SAFETY: as above.
        let description = unsafe { PACK_DESCRIPTION.read(info.description) }?;
        if description.chars().any(char::is_control) {
            return Err("the Pack's description has a control character");
        }
        // SAFETY: as above.
        let lua_prelude = unsafe { PACK_LUA_PRELUDE.read(info.lua_prelude) }?;
        session.packs.push((name, description, lua_prelude));
        Ok(RV_OK)
    })
}

/// One library-extension entry found in a Plugin directory.
pub(crate) enum ListedEntry {
    /// A regular file (or symlink to one) ready to open.
    File(PathBuf),
    /// An entry whose metadata could not be read; recorded as a per-file
    /// open failure without stopping sibling libraries.
    Failed { path: PathBuf, cause: io::Error },
}

#[cfg(test)]
impl ListedEntry {
    fn path(&self) -> &Path {
        match self {
            ListedEntry::File(path) | ListedEntry::Failed { path, .. } => path,
        }
    }
}

/// The top-level regular files in `directory` whose extension is
/// `std::env::consts::DLL_EXTENSION`, sorted by file name, each made
/// absolute with `std::path::absolute`. Other files and subdirectories are
/// ignored, and the extension is compared exactly. A symbolic link to a
/// regular file counts as that file, and a link that leads nowhere is
/// ignored. An entry whose metadata fails with another error is returned as
/// [`ListedEntry::Failed`] so sibling libraries still load.
///
/// # Errors
/// Returns a universal `PluginLoadFailed` error (`Reason = "directory"`,
/// `Path = directory`) when `directory` itself cannot be resolved or read.
pub(crate) fn plugin_files(directory: &Path) -> Result<Vec<ListedEntry>, Error> {
    // A closure, because `std::fs::metadata` as a function item is generic
    // over its argument and is not `Fn(&Path)` for every lifetime.
    list_plugin_files(directory, |path| std::fs::metadata(path))
}

/// The body of [`plugin_files`], with the metadata read passed in. A test
/// needs that seam: `std::fs::Metadata` cannot be constructed, and a real
/// entry whose metadata fails needs a symbolic link loop that only Unix can
/// make cheaply.
fn list_plugin_files(
    directory: &Path,
    metadata: impl Fn(&Path) -> io::Result<std::fs::Metadata>,
) -> Result<Vec<ListedEntry>, Error> {
    let dir_err = |cause: io::Error| {
        let mut error = make_load_error("directory", "the Plugin directory could not be read")
            .with_cause(&cause);
        error
            .facts
            .insert(ErrorFact::Path, directory.display().to_string().into());
        error
    };
    let abs_dir = std::path::absolute(directory).map_err(dir_err)?;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&abs_dir).map_err(dir_err)? {
        let entry = entry.map_err(dir_err)?;
        let path = entry.path();
        if path.extension() != Some(OsStr::new(DLL_EXTENSION)) {
            continue;
        }
        // `metadata` follows a link.
        let listed = match is_regular_file(metadata(&path)) {
            Ok(true) => ListedEntry::File(abs_dir.join(entry.file_name())),
            Ok(false) => continue,
            Err(cause) => ListedEntry::Failed {
                path: abs_dir.join(entry.file_name()),
                cause,
            },
        };
        entries.push((entry.file_name(), listed));
    }
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(entries.into_iter().map(|(_, entry)| entry).collect())
}

/// Whether `metadata`, read for an entry the directory listing returned,
/// is a regular file. A `NotFound` error means the entry is not one: a
/// link that leads nowhere, or an entry removed since the listing. Any
/// other error, such as a permission error, is returned, so the entry
/// does not silently vanish from the Plugin directory's report.
fn is_regular_file(metadata: io::Result<std::fs::Metadata>) -> io::Result<bool> {
    match metadata {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Opens the library at `path` and resolves `ENTRY_POINT`. The entry point
/// is valid only while the returned library stays open. When the symbol is
/// missing, the library closes before this returns.
pub(crate) fn open_entry(path: &Path) -> Result<(libloading::Library, PluginEntry), Error> {
    #[cfg(target_os = "windows")]
    let opened = {
        use libloading::os::windows::{
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
        // SAFETY: the path is absolute, as LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
        // requires. Opening a library runs its initialization code, which the
        // contract in `load_plugin_dir`'s documentation covers, and its
        // dependencies resolve only beside it or from System32.
        unsafe { libloading::os::windows::Library::load_with_flags(path, flags) }
            .map(libloading::Library::from)
    };
    #[cfg(not(target_os = "windows"))]
    let opened = {
        // SAFETY: opening a library runs its initialization code, which the
        // contract in `load_plugin_dir`'s documentation covers.
        unsafe { libloading::Library::new(path) }
    };
    let library = opened.map_err(|error| {
        make_load_error("open", "the library could not be opened").with_cause(&error)
    })?;
    let entry = {
        // SAFETY: the C contract gives `runvil_plugin` the shape of
        // `PluginEntry`, and `ENTRY_POINT` ends in NUL.
        let symbol = unsafe { library.get::<PluginEntry>(ENTRY_POINT) }.map_err(|error| {
            make_load_error("missing_entry", "runvil_plugin is missing").with_cause(&error)
        })?;
        *symbol
    };
    Ok((library, entry))
}

/// Why one Plugin did not load, or one of its Packs did not go into the
/// registry: a `PluginLoadFailed` error with `message` and the `Reason`
/// fact `reason`, one of `open`, `missing_entry`, `refused`, `misuse`,
/// `status`, `undescribed`, `duplicate`, or `pack`.
pub(crate) fn make_load_error(reason: &str, message: impl Into<String>) -> Error {
    let code = ErrorCode::PluginLoadFailed;
    let mut error = Error::new(code, message, code.prose());
    error.facts.insert(ErrorFact::Reason, reason.into());
    error
}

/// A live Plugin instance: the entry point, the pointer RV_PLUGIN_LOAD set,
/// the session that load's `ctx` points at, and, for a library Plugin, its
/// library. Dropping it sends RV_PLUGIN_UNLOAD once, and fields drop in
/// declaration order after `Drop::drop`, so `_ctx` is freed and `_library`
/// is closed only after RV_PLUGIN_UNLOAD returns.
pub(crate) struct Instance {
    pub(crate) entry: PluginEntry,
    pub(crate) plugin: *mut c_void,
    _ctx: Box<Session>,
    _library: Option<libloading::Library>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        let mut call = new_call(RV_PLUGIN_UNLOAD, self.plugin);
        // SAFETY: an `Instance` is made only from a successful
        // RV_PLUGIN_LOAD, so `entry` follows the contract and `plugin` is
        // the pointer it set, and this drop is the only unload.
        let _status = session::closed(|| unsafe { (self.entry)(&raw mut call) });
    }
}

// SAFETY: the `# Threads and lifetime` section of `runvil-plugin-sys` lets
// every verb but RV_PLUGIN_LOAD come on any thread, the loader never reads
// through `plugin`, and after its load returned the loader only frees the
// `ctx`, which any thread may do.
unsafe impl Send for Instance {}
// SAFETY: the same section lets calls that name one Plugin instance run at
// the same time, and `&self` only hands out the entry point and the
// pointer those calls pass back.
unsafe impl Sync for Instance {}

/// Loads the top-level libraries in `directory` in file-name order.
/// Each library gets one result. The first Plugin with each name wins;
/// later duplicates unload immediately. An unreadable directory yields
/// a single failure. Other failures leave sibling libraries eligible.
///
/// This safe function runs foreign code: opening a library runs its
/// initialization code, and each `runvil_plugin` it calls has no way to be
/// checked, because Rust cannot check the C contract. So a Host points it
/// only at a directory of libraries it trusts, and each `runvil_plugin`
/// must follow the contract in `runvil-plugin-sys` and must not unwind.
#[must_use]
pub fn load_plugin_dir(directory: &Path) -> Vec<Result<Arc<Plugin>, Error>> {
    load_plugin_dir_with(directory, &HostResources::new())
}

/// Loads trusted directory entries with `resources` read once per load.
/// Individual failures keep their ordering.
#[must_use]
pub fn load_plugin_dir_with(
    directory: &Path,
    resources: &HostResources,
) -> Vec<Result<Arc<Plugin>, Error>> {
    let entries = match plugin_files(directory) {
        Ok(entries) => entries,
        Err(error) => return vec![Err(error)],
    };
    let mut names = BTreeSet::new();
    entries
        .into_iter()
        .map(|entry| match entry {
            ListedEntry::File(path) => {
                let plugin = load_library(&path, resources)?;
                if !names.insert(plugin.name().to_owned()) {
                    let mut repeat = make_load_error(
                        "duplicate",
                        format!(
                            "a Plugin named {} was already loaded from this directory",
                            plugin.name()
                        ),
                    );
                    repeat.facts.insert(ErrorFact::Name, plugin.name().into());
                    return Err(with_path(repeat, &path));
                }
                Ok(plugin)
            }
            ListedEntry::Failed { path, cause } => {
                let failure =
                    make_load_error("open", "the library could not be opened").with_cause(&cause);
                Err(with_path(failure, &path))
            }
        })
        .collect()
}

/// Opens the library at `path` and loads its Plugin. Relative paths
/// resolve against the working directory. As for [`load_plugin_dir`],
/// the Host must trust the library and its entry point.
///
/// # Errors
/// Returns `PluginLoadFailed` with the library path if the library cannot
/// be opened, lacks `runvil_plugin`, or its Plugin fails to load.
pub fn load_plugin_file(path: &Path) -> Result<Arc<Plugin>, Error> {
    load_plugin_file_with(path, &HostResources::new())
}

/// Loads a trusted library with `resources` read before invoking `RV_PLUGIN_LOAD`.
///
/// # Errors
/// As for [`load_plugin_file`].
pub fn load_plugin_file_with(path: &Path, resources: &HostResources) -> Result<Arc<Plugin>, Error> {
    let absolute = std::path::absolute(path).map_err(|cause| {
        let failure = make_load_error("open", "the library could not be opened").with_cause(&cause);
        with_path(failure, path)
    })?;
    load_library(&absolute, resources)
}

/// Both callers resolve the path before opening a library, as Windows requires.
fn load_library(path: &Path, resources: &HostResources) -> Result<Arc<Plugin>, Error> {
    open_entry(path)
        .and_then(|(library, entry)| {
            let source = PluginSource::Library(path.to_owned());
            // SAFETY: both public loading functions require a trusted entry
            // following the contract, and `library` owns that entry.
            unsafe { load(source, entry, Some(library), resources) }
        })
        .map_err(|error| with_path(error, path))
}

/// Loads a linked Plugin. The Host must trust `entry` to follow the C
/// contract in `runvil-plugin-sys` and never unwind.
///
/// # Errors
/// Returns `PluginLoadFailed` if the Plugin refuses, misuses a callback,
/// returns an error status or fails to describe itself.
pub fn load_plugin(entry: PluginEntry) -> Result<Arc<Plugin>, Error> {
    load_plugin_with(entry, &HostResources::new())
}

/// Loads a trusted linked entry with `resources` read before invoking `RV_PLUGIN_LOAD`.
///
/// # Errors
/// As for [`load_plugin`].
pub fn load_plugin_with(
    entry: PluginEntry,
    resources: &HostResources,
) -> Result<Arc<Plugin>, Error> {
    // SAFETY: the Host supplies a trusted linked entry as for load_plugin.
    unsafe { load(PluginSource::Linked, entry, None, resources) }
}

/// Loads trusted libraries as [`load_plugin_dir`] does (passing `resources`
/// at load) and registers each accepted Pack with a standalone factory. Each
/// factory invocation owns its own attachment and run, using `resources` from
/// load through tool calls.
#[must_use = "the report lists load and registration failures"]
pub fn insert_plugin_dir(
    packs: &mut PackRegistry,
    directory: &Path,
    resources: &HostResources,
) -> PluginReport {
    register(packs, load_plugin_dir_with(directory, resources), resources)
}

/// Loads a trusted library as [`load_plugin_file`] does (passing `resources`
/// at load) and registers its Packs as [`insert_plugin_dir`] does.
#[must_use = "the report lists load and registration failures"]
pub fn insert_plugin_file(
    packs: &mut PackRegistry,
    path: &Path,
    resources: &HostResources,
) -> PluginReport {
    register(packs, [load_plugin_file_with(path, resources)], resources)
}

/// `error` with the library's `path` as its `Path` fact.
fn with_path(mut error: Error, path: &Path) -> Error {
    error
        .facts
        .insert(ErrorFact::Path, path.display().to_string().into());
    error
}

/// Sends `entry` RV_PLUGIN_LOAD and, when that succeeds, makes the Plugin
/// that owns its instance, `library` and Pack descriptors.
/// When it fails, `library` drops at once,
/// and no RV_PLUGIN_UNLOAD is sent.
///
/// # Safety
/// `entry` must follow the C contract in `runvil-plugin-sys` and must not
/// unwind, and `library`, when there is one, must be the library `entry`
/// came from.
unsafe fn load(
    source: PluginSource,
    entry: PluginEntry,
    library: Option<libloading::Library>,
    resources: &HostResources,
) -> Result<Arc<Plugin>, Error> {
    let resource_text = read_resources(resources)?;
    let mut call = RvCall {
        resources: session::rv_str(&resource_text),
        ..new_call(RV_PLUGIN_LOAD, ptr::null_mut())
    };
    let mut session = Box::new(Session::new(RV_PLUGIN_LOAD));
    let status = session::open_in(&mut session, |ctx| {
        let args = RvLoadArgs {
            size: size_field::<RvLoadArgs>(),
            reserved: 0,
            ctx,
            refuse: session::refuse::<RV_PLUGIN_LOAD>,
            describe_plugin,
            insert_pack,
            reserved_credentials: zero_str(),
        };
        call.args = (&raw const args).cast();
        // SAFETY: the caller guarantees `entry` follows the contract, and
        // `call` is a live `RvCall` that nothing else uses, whose `args`
        // is live for the call.
        unsafe { entry(&raw mut call) }
    });
    if let Some(reason) = session.refusal.take() {
        let reason = if resource_text == "{}" {
            reason
        } else {
            "startup configuration declined".to_owned()
        };
        return Err(make_load_error(
            "refused",
            format!("the Plugin refused: {reason}"),
        ));
    }
    if let Some(reason) = session.misuse.take() {
        return Err(make_load_error(
            "misuse",
            format!("the Plugin misused the load functions: {reason}"),
        ));
    }
    if status != RV_OK {
        return Err(make_load_error(
            "status",
            format!("RV_PLUGIN_LOAD returned status {status}"),
        ));
    }
    let Some((name, version)) = session.described.take() else {
        return Err(make_load_error(
            "undescribed",
            "RV_PLUGIN_LOAD returned without describing the Plugin".to_owned(),
        ));
    };
    let packs = mem::take(&mut session.packs)
        .into_iter()
        .map(|(name, description, prelude)| PackDescriptor {
            fqn: name.into(),
            description: description.into(),
            prelude: (!prelude.is_empty()).then(|| prelude.into()),
            help: None,
        })
        .collect();
    Ok(Arc::new(Plugin {
        info: PluginInfo {
            name,
            version,
            source,
        },
        packs,
        instance: Instance {
            entry,
            plugin: call.plugin,
            _ctx: session,
            _library: library,
        },
        slots: Slots::default(),
    }))
}

/// Loads a trusted linked entry as [`load_plugin`] does and registers its
/// Packs as [`insert_plugin_dir`] does. Only accepted factories retain the
/// Plugin. Use [`load_plugin`] directly to retain a zero-Pack Plugin.
#[must_use = "the report lists load and registration failures"]
pub fn insert_plugin(
    packs: &mut PackRegistry,
    entry: PluginEntry,
    resources: &HostResources,
) -> PluginReport {
    register(packs, [load_plugin_with(entry, resources)], resources)
}

/// The report of a step that loads no Plugin of the C contract, such as a
/// Rust Plugin's `install`: it holds no Plugin, and it holds the failure
/// of `outcome` when there is one.
#[must_use]
pub fn make_report(outcome: Result<(), Error>) -> PluginReport {
    PluginReport {
        plugins: Vec::new(),
        failures: outcome.err().into_iter().collect(),
    }
}

/// Owned diagnostics for one installation step, independent of the
/// lifetime of any loaded Plugin or library.
#[derive(Debug)]
pub struct PluginReport {
    plugins: Vec<PluginInfo>,
    failures: Vec<Error>,
}

impl PluginReport {
    /// Collects a step's metadata and failures in their original order.
    #[must_use]
    pub fn new(plugins: Vec<PluginInfo>, failures: Vec<Error>) -> Self {
        Self { plugins, failures }
    }

    /// Every Plugin this call loaded, in load order.
    #[must_use]
    pub fn plugins(&self) -> &[PluginInfo] {
        &self.plugins
    }

    /// Failures follow the order of the load results, by file name for
    /// a directory. Each successful load contributes its Pack refusals
    /// in declaration order at that position, even though loading the
    /// directory finishes before registration starts. A failed load and a Pack
    /// the registry refused are each a `PluginLoadFailed` error whose
    /// message says why, with the failure's kind as its `Reason` fact,
    /// the library's path as its `Path` fact when the Plugin came from a
    /// library, and, for a repeated Plugin name or a refused Pack, that
    /// name as its `Name` fact. The report of a step that loads no
    /// Plugin of the C contract holds the failure of that step as it is.
    #[must_use]
    pub fn failures(&self) -> &[Error] {
        &self.failures
    }
}

/// Reports a registry refusal for either a scoped or a standalone Pack.
#[must_use]
pub fn pack_failure(plugin: &Plugin, fqn: &str, refusal: &Error) -> Error {
    let mut error = make_load_error(
        "pack",
        format!(
            "the Pack {fqn} of the Plugin {} was not inserted",
            plugin.name()
        ),
    )
    .with_cause(refusal);
    error.facts.insert(ErrorFact::Name, fqn.into());
    match plugin.source() {
        PluginSource::Library(path) => with_path(error, path),
        PluginSource::Linked => error,
    }
}

fn register(
    packs: &mut PackRegistry,
    loaded: impl IntoIterator<Item = Result<Arc<Plugin>, Error>>,
    resources: &HostResources,
) -> PluginReport {
    let mut report = make_report(Ok(()));
    for result in loaded {
        let plugin = match result {
            Ok(plugin) => plugin,
            Err(error) => {
                report.failures.push(error);
                continue;
            }
        };
        report.plugins.push(plugin.info());
        for info in plugin.packs() {
            let factory = crate::pack::EntryPackFactory::new(
                Arc::clone(&plugin),
                Arc::clone(&info.fqn),
                resources.clone(),
            );
            if let Err(refusal) = packs.insert(info.clone(), factory) {
                report
                    .failures
                    .push(pack_failure(&plugin, &info.fqn, &refusal));
            }
        }
    }
    report
}

/// Where a Plugin's entry point came from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginSource {
    /// A dynamic library at this absolute path, as `std::path::absolute`
    /// made it.
    Library(PathBuf),
    /// Compiled into the Host, which names its entry point with
    /// `PluginSetBuilder::with_plugin`.
    Linked,
}

/// The identity and origin reported by a successful load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInfo {
    name: String,
    version: String,
    source: PluginSource,
}

impl PluginInfo {
    /// The name the Plugin gave `describe_plugin`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The version the Plugin gave `describe_plugin`.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Where its entry point came from.
    #[must_use]
    pub fn source(&self) -> &PluginSource {
        &self.source
    }
}

/// One Plugin that loaded and named itself, shared through `Arc`. It owns
/// its instance and, for a library Plugin, its library. Each Pack it
/// inserted and each Pack instance made from one holds an `Arc` of it.
/// When the last `Arc` drops, it sends RV_PLUGIN_UNLOAD, then closes the
/// library, and only then frees what the wakers of its tool calls point
/// at.
pub struct Plugin {
    info: PluginInfo,
    packs: Vec<PackDescriptor>,
    /// Its drop sends RV_PLUGIN_UNLOAD and then closes the library.
    pub(crate) instance: Instance,
    /// What the `ctx` of each tool call's waker points at. Fields drop
    /// in declaration order, and this one is declared after `instance`, so
    /// the slots are freed only after RV_PLUGIN_UNLOAD has returned. The
    /// Plugin may wake a call until then.
    pub(crate) slots: Slots,
}

impl Plugin {
    /// Copies the load metadata for use after the Plugin unloads.
    #[must_use]
    pub fn info(&self) -> PluginInfo {
        self.info.clone()
    }

    /// The validated Packs offered at load, in declaration order.
    /// A cloned descriptor shares the text without retaining the load.
    #[must_use]
    pub fn packs(&self) -> &[PackDescriptor] {
        &self.packs
    }

    /// The name the Plugin gave `describe_plugin`.
    #[must_use]
    pub fn name(&self) -> &str {
        self.info.name()
    }

    /// The version the Plugin gave `describe_plugin`.
    #[must_use]
    pub fn version(&self) -> &str {
        self.info.version()
    }

    /// Where its entry point came from.
    #[must_use]
    pub fn source(&self) -> &PluginSource {
        self.info.source()
    }
}

/// Shows the name, version, and source, never the library or the instance.
impl fmt::Debug for Plugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plugin")
            .field("name", &self.name())
            .field("version", &self.version())
            .field("source", self.source())
            .finish_non_exhaustive()
    }
}
