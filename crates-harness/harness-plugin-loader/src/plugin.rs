//! The public surface and C-ABI plugin lifecycle: [`HostResources`],
//! the `RvHost` table, `RV_PLUGIN_LOAD` and `RV_PLUGIN_UNLOAD`, opening
//! and listing dynamic libraries, [`Plugin`], [`PluginReport`],
//! [`PluginSource`], and inserting the library Plugins in a directory,
//! the library Plugin in one file, or a linked Plugin.

use std::collections::BTreeMap;
use std::env::consts::DLL_EXTENSION;
use std::ffi::{OsStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, io, mem, ptr};

use runvil_plugin::{Error, ErrorCode, ErrorFact, PackId, PackInfo, PackRegistry};
use runvil_plugin_sys::{
    PluginEntry, RV_API_MAJOR, RV_API_MINOR, RV_MAX_LINE, RV_MAX_NAME, RV_MAX_TOOL_TEXT, RV_OK,
    RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD, RvCall, RvHost, RvLoadArgs, RvPackInfo, RvPluginInfo,
    RvStatus, RvVerb,
};
use serde_json::{Map, Value};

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

#[cfg(test)]
#[path = "plugin-tests-resources.rs"]
mod resources_tests;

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

/// Reads one resource as it is now, or `None` when the Host has none to
/// offer right now.
type Read = Arc<dyn Fn() -> Option<Value> + Send + Sync>;

/// The resources a Host offers every Plugin it loads through the C
/// contract: JSON values under `vendor/name` names, such as
/// `runvil/web-search`. What a resource holds is between the Host and the
/// Plugins that read it.
///
/// A Host fills one and hands it to the builder of its `Host`, with
/// `HostBuilder::with_resources`, or to `insert_plugin_dir`. Every tool
/// call of a Plugin loaded with it is then lent
/// the resources as they are when the call starts. A clone shares the
/// functions. Its `Debug` lists the names and never a value, because a
/// value can hold a key.
#[derive(Clone, Default)]
pub struct HostResources {
    /// The function that reads each resource, by the resource's name.
    readers: BTreeMap<String, Read>,
}

impl HostResources {
    /// Resources that offer nothing.
    #[must_use]
    pub fn new() -> HostResources {
        HostResources::default()
    }

    /// Offers what `read` returns under `name`. The loader calls `read`
    /// each time a tool call starts, on the run's own task, so it
    /// returns at once. `None` leaves the resource out of that call. A
    /// `read` that panics ends that one tool call, as a panic in the
    /// call does.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error that
    /// names `name`, with the reason `invalid_name` when `name` is not a
    /// vendor and a name joined by `/`, each one name segment as in a
    /// Pack's name, and `duplicate_name` when `name` is offered already.
    /// The resources stay as they were on either error.
    pub fn provide(
        &mut self,
        name: &str,
        read: impl Fn() -> Option<Value> + Send + Sync + 'static,
    ) -> Result<(), Error> {
        let two_segments = name
            .split_once('/')
            .is_some_and(|(vendor, resource)| is_segment(vendor) && is_segment(resource));
        if !two_segments {
            return Err(make_refusal_error(
                "invalid_name",
                format!("resource name `{name}` is not a vendor/name pair"),
                name,
            ));
        }
        if self.readers.contains_key(name) {
            return Err(make_refusal_error(
                "duplicate_name",
                format!("resource `{name}` is already offered"),
                name,
            ));
        }
        self.readers.insert(name.to_owned(), Arc::new(read));
        Ok(())
    }

    /// The JSON text of the resources as they are now: an object with one
    /// key for each resource whose function returns a value, in name
    /// order, and `{}` when none does. It calls each function once.
    pub(crate) fn text(&self) -> String {
        let object: Map<String, Value> = self
            .readers
            .iter()
            .filter_map(|(name, read)| Some((name.clone(), read()?)))
            .collect();
        Value::Object(object).to_string()
    }
}

impl fmt::Debug for HostResources {
    /// Lists the names offered, never a value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostResources")
            .field(
                "names",
                &fmt::from_fn(|f| f.debug_list().entries(self.readers.keys()).finish()),
            )
            .finish()
    }
}

/// The refusal of a resource: an `InvalidValue` that names the resource,
/// with the broken rule as its reason. Its prose is its message, which
/// names the resource and the rule.
fn make_refusal_error(reason: &'static str, message: String, name: &str) -> Error {
    let mut error = Error::new(ErrorCode::InvalidValue, message.clone(), message);
    error.facts.insert(ErrorFact::Name, Value::from(name));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

/// An `RvCall` that sends `verb` to the Plugin instance `plugin`, with the
/// loader's `RvHost` table and nothing else set.
pub(crate) fn new_call(verb: RvVerb, plugin: *mut c_void) -> RvCall {
    RvCall {
        size: size_field::<RvCall>(),
        verb,
        host: &raw const HOST,
        plugin,
        pack_run: ptr::null_mut(),
        args: ptr::null(),
        tool_call: ptr::null_mut(),
    }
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
        // contract in `insert_plugin_dir`'s documentation covers, and its
        // dependencies resolve only beside it or from System32.
        unsafe { libloading::os::windows::Library::load_with_flags(path, flags) }
            .map(libloading::Library::from)
    };
    #[cfg(not(target_os = "windows"))]
    let opened = {
        // SAFETY: opening a library runs its initialization code, which the
        // contract in `insert_plugin_dir`'s documentation covers.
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

/// Opens every dynamic library in `directory`, in file-name order, loads
/// each one's Plugin by sending it RV_PLUGIN_LOAD, and inserts the Packs
/// that Plugin offers into `packs`. A file that can't be opened, has no
/// `runvil_plugin`, fails to load, or repeats a Plugin name this call
/// already loaded is recorded in the report as a failure, and one Plugin's
/// failure never stops the others. A repeat did load, so it is unloaded
/// and dropped, and none of its Packs go in. A Pack that `packs` refuses,
/// such as one whose name it already holds, is recorded as a failure too,
/// and the Plugin's other Packs still go in. A dependency library beside a
/// Plugin is opened too, and reported as missing `runvil_plugin`. Names
/// are unique within one call, and nothing remembers them across calls.
///
/// Each Pack that goes in keeps its Plugin loaded for as long as `packs`,
/// or what a Host builds from it, holds the Pack.
///
/// Each Plugin that loads keeps a clone of `resources`, and every tool
/// call of its Packs is lent what `resources` offers as the call starts.
///
/// This safe function runs foreign code: opening a library runs its
/// initialization code, and each `runvil_plugin` it calls has no way to be
/// checked, because Rust cannot check the C contract. So a Host points it
/// only at a directory of libraries it trusts, and each `runvil_plugin`
/// must follow the contract in `runvil-plugin-sys` and must not unwind.
///
/// When `directory` itself cannot be read, the report holds one
/// `PluginLoadFailed` failure with `Reason = "directory"` and `Path =
/// directory`. When a single library-extension entry's metadata cannot be
/// read, the report records an `"open"` failure naming that entry and
/// continues loading the remaining libraries.
#[must_use = "the report holds each failure, and a Plugin that inserted no Pack unloads when \
              the report drops"]
pub fn insert_plugin_dir(
    packs: &mut PackRegistry,
    directory: &Path,
    resources: &HostResources,
) -> PluginReport {
    let mut report = make_report(Ok(()));
    let entries = match plugin_files(directory) {
        Ok(entries) => entries,
        Err(error) => {
            report.failures.push(error);
            return report;
        }
    };
    for entry in entries {
        match entry {
            ListedEntry::File(path) => report.insert_library(packs, &path, resources),
            ListedEntry::Failed { path, cause } => {
                let failure =
                    make_load_error("open", "the library could not be opened").with_cause(&cause);
                report.failures.push(with_path(failure, &path));
            }
        }
    }
    report
}

/// Opens the dynamic library at `path`, loads its Plugin by sending it
/// RV_PLUGIN_LOAD, and inserts the Packs that Plugin offers into `packs`,
/// as [`insert_plugin_dir`] does for each library it finds. The report
/// holds the Plugin when it loaded, and each failure with the library's
/// path: a file that can't be opened, has no `runvil_plugin`, or fails to
/// load, and each Pack that `packs` refuses, while the Plugin and its
/// other Packs stay. A relative `path` resolves against the working
/// directory, and a path that cannot be made absolute fails as a library
/// that can't be opened.
///
/// Each Pack that goes in keeps its Plugin loaded for as long as `packs`,
/// or what a Host builds from it, holds the Pack. The Plugin keeps a
/// clone of `resources`, and every tool call of its Packs is lent what
/// `resources` offers as the call starts.
///
/// This safe function runs foreign code, as [`insert_plugin_dir`] does:
/// a Host names only a library it trusts, whose `runvil_plugin` must
/// follow the contract in `runvil-plugin-sys` and must not unwind.
#[must_use = "the report holds each failure, and a Plugin that inserted no Pack unloads when \
              the report drops"]
pub fn insert_plugin_file(
    packs: &mut PackRegistry,
    path: &Path,
    resources: &HostResources,
) -> PluginReport {
    let mut report = make_report(Ok(()));
    // The loader opens a library by an absolute path, as Windows requires.
    match std::path::absolute(path) {
        Ok(path) => report.insert_library(packs, &path, resources),
        Err(error) => {
            let failure =
                make_load_error("open", "the library could not be opened").with_cause(&error);
            report.failures.push(with_path(failure, path));
        }
    }
    report
}

/// `error` with the library's `path` as its `Path` fact.
fn with_path(mut error: Error, path: &Path) -> Error {
    error
        .facts
        .insert(ErrorFact::Path, path.display().to_string().into());
    error
}

type InsertedPack = (String, String, String);

/// Sends `entry` RV_PLUGIN_LOAD and, when that succeeds, makes the Plugin
/// that owns its instance and `library` and keeps a clone of `resources`,
/// beside the Packs it inserted. When it fails, `library` drops at once,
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
) -> Result<(Plugin, Vec<InsertedPack>), Error> {
    let mut call = new_call(RV_PLUGIN_LOAD, ptr::null_mut());
    let mut session = Box::new(Session::new(RV_PLUGIN_LOAD));
    let status = session::open_in(&mut session, |ctx| {
        let args = RvLoadArgs {
            size: size_field::<RvLoadArgs>(),
            reserved: 0,
            ctx,
            refuse: session::refuse::<RV_PLUGIN_LOAD>,
            describe_plugin,
            insert_pack,
        };
        call.args = (&raw const args).cast();
        // SAFETY: the caller guarantees `entry` follows the contract, and
        // `call` is a live `RvCall` that nothing else uses, whose `args`
        // is live for the call.
        unsafe { entry(&raw mut call) }
    });
    if let Some(reason) = session.refusal.take() {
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
    let packs = mem::take(&mut session.packs);
    let plugin = Plugin {
        name,
        version,
        source,
        instance: Instance {
            entry,
            plugin: call.plugin,
            _ctx: session,
            _library: library,
        },
        resources: resources.clone(),
        slots: Slots::default(),
    };
    Ok((plugin, packs))
}

/// Loads a Plugin linked into the Host by sending `entry` RV_PLUGIN_LOAD,
/// inserts the Packs it offers into `packs`, and reports what came of it,
/// as [`insert_plugin_dir`] reports each library. `entry` must follow the
/// C contract in `runvil-plugin-sys`, as a library's must.
///
/// A Plugin that loads is the report's one Plugin. A Pack that `packs`
/// refuses, such as one whose name it already holds, is a failure of the
/// report, and the Plugin and its other Packs stay. A Plugin that
/// refuses, misuses the load functions, or does not describe itself is
/// the report's one failure, and the report then holds no Plugin. A
/// failure of a linked Plugin has no `Path` fact.
///
/// Each Pack that goes in keeps the Plugin loaded for as long as `packs`,
/// or what a Host builds from it, holds the Pack.
///
/// The Plugin keeps a clone of `resources`, and every tool call of its
/// Packs is lent what `resources` offers as the call starts.
///
/// This safe function runs foreign code: it calls `entry` with no way to
/// check it, so a Host passes only an entry point it trusts, and `entry`
/// must not unwind.
#[must_use = "the report holds each failure, and a Plugin that inserted no Pack unloads when \
              the report drops"]
pub fn insert_plugin(
    packs: &mut PackRegistry,
    entry: PluginEntry,
    resources: &HostResources,
) -> PluginReport {
    let mut report = make_report(Ok(()));
    // SAFETY: this function's documentation requires `entry` to follow the
    // C contract and not unwind, and a linked Plugin has no library.
    match unsafe { load(PluginSource::Linked, entry, None, resources) } {
        Ok((plugin, inserted)) => report.record(packs, plugin, inserted, None),
        Err(error) => report.failures.push(error),
    }
    report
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

/// What one call that loads Plugins loaded and what failed. It holds one
/// `Arc` of each Plugin it loaded; dropping it releases only that hold.
#[derive(Debug)]
pub struct PluginReport {
    plugins: Vec<Arc<Plugin>>,
    failures: Vec<Error>,
}

impl PluginReport {
    /// Every Plugin this call loaded, in load order.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<Plugin>] {
        &self.plugins
    }

    /// Every failure, in the order it happened. A failed load and a Pack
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

    /// Opens the library at the absolute `path`, loads its Plugin, and
    /// records what came of it: the Plugin with its Packs inserted into
    /// `packs`, or the failure with `path`. A Plugin whose name this
    /// report holds already did load, so it is unloaded again, none of
    /// its Packs go in, and it is recorded as a `duplicate` failure.
    fn insert_library(&mut self, packs: &mut PackRegistry, path: &Path, resources: &HostResources) {
        let loaded = open_entry(path).and_then(|(library, entry)| {
            let source = PluginSource::Library(path.to_owned());
            // SAFETY: the documentation of `insert_plugin_dir` and of
            // `insert_plugin_file` requires every `runvil_plugin` to follow
            // the C contract and not unwind, and `library` is the library
            // `entry` came from.
            unsafe { load(source, entry, Some(library), resources) }
        });
        match loaded {
            Ok((plugin, _)) if self.plugins.iter().any(|p| p.name == plugin.name) => {
                let mut repeat = make_load_error(
                    "duplicate",
                    format!(
                        "a Plugin named {} was already loaded from this directory",
                        plugin.name
                    ),
                );
                repeat
                    .facts
                    .insert(ErrorFact::Name, plugin.name.as_str().into());
                self.failures.push(with_path(repeat, path));
                // It did load, so this drop sends RV_PLUGIN_UNLOAD and then
                // closes its library, like any other Plugin's.
                drop(plugin);
            }
            Ok((plugin, inserted)) => self.record(packs, plugin, inserted, Some(path)),
            Err(error) => self.failures.push(with_path(error, path)),
        }
    }

    /// Records the loaded `plugin`, from a library or linked: inserts
    /// each Pack it offered into `packs`, adds the failure of each one
    /// `packs` refused, with `path` when the Plugin came from a library,
    /// and adds the Plugin.
    ///
    /// A `PackInfo` borrows its text for `'static`, and a Plugin's text
    /// lives only as long as the Plugin, so each Pack's name and
    /// description are leaked: a few bytes for each Pack, once for each
    /// insert.
    fn record(
        &mut self,
        packs: &mut PackRegistry,
        plugin: Plugin,
        inserted: Vec<InsertedPack>,
        path: Option<&Path>,
    ) {
        let plugin = Arc::new(plugin);
        for (name, description, lua_prelude) in inserted {
            let fqn: &'static str = String::leak(name);
            let mut info = PackInfo::new(fqn).description(String::leak(description));
            if !lua_prelude.is_empty() {
                info = info.prelude(String::leak(lua_prelude));
            }
            let owner = Arc::clone(&plugin);
            let factory = move |id: &PackId| crate::pack::new_pack(&owner, fqn, id);
            if let Err(refusal) = packs.insert(info, factory) {
                let mut error = make_load_error(
                    "pack",
                    format!(
                        "the Pack {fqn} of the Plugin {} was not inserted: {refusal}",
                        plugin.name
                    ),
                )
                .with_cause(&refusal);
                error.facts.insert(ErrorFact::Name, fqn.into());
                self.failures.push(match path {
                    Some(path) => with_path(error, path),
                    None => error,
                });
            }
        }
        self.plugins.push(plugin);
    }
}

/// Where a Plugin's entry point came from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginSource {
    /// A dynamic library at this absolute path, as `std::path::absolute`
    /// made it.
    Library(PathBuf),
    /// Compiled into the Host, which names its entry point with
    /// `HostBuilder::with_plugin`.
    Linked,
}

/// One Plugin that loaded and named itself, shared through `Arc`. It owns
/// its instance and, for a library Plugin, its library. Each Pack it
/// inserted and each Pack instance made from one holds an `Arc` of it.
/// When the last `Arc` drops, it sends RV_PLUGIN_UNLOAD, then closes the
/// library, and only then frees what the wakers of its tool calls point
/// at.
pub struct Plugin {
    /// At most 64 bytes, one name segment.
    name: String,
    /// Non-empty, at most 64 bytes, no control characters.
    version: String,
    source: PluginSource,
    /// Its drop sends RV_PLUGIN_UNLOAD and then closes the library.
    pub(crate) instance: Instance,
    /// What the Host offers the Plugin, which each of its tool calls is
    /// lent as the call starts.
    pub(crate) resources: HostResources,
    /// What the `ctx` of each tool call's waker points at. Fields drop
    /// in declaration order, and this one is declared after `instance`, so
    /// the slots are freed only after RV_PLUGIN_UNLOAD has returned. The
    /// Plugin may wake a call until then.
    pub(crate) slots: Slots,
}

impl Plugin {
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

/// Shows the name, version, and source, never the library or the instance.
impl fmt::Debug for Plugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plugin")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}
