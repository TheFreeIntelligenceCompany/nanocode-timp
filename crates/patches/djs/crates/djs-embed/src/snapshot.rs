//! [`Snapshot`]: a VM image after the host's setup, compiled once and shared.

use std::borrow::Cow;
use std::sync::Arc;

use djs_core::compiler::CompileOptions;
use djs_core::heap::Heap;
use djs_core::value::Value as Raw;
use djs_core::vm::{ExecOptions, IMAGE_DEPS, IMPORT_FN_ID, ImageDeps, Status, Vm, VmOptions};

use crate::instance::{answer_imports, exception, guard_vm};
use crate::module::{Adapter, Export, SharedLoader};
use crate::value::{to_raw, wire_error};
use crate::{Data, Error, Instance, Limits, Loader, ModuleSource, SyntheticModule, Value};

/// JavaScript source with its name (for stack traces and syntax errors).
#[derive(Clone, Debug)]
pub struct Source {
    name: String,
    text: String,
    kind: SourceKind,
}

/// How a [`Source`] is compiled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceKind {
    /// A classic script: its top-level declarations become globals
    Script,
    /// An ES module: its name is its key, its imports go through the snapshot's
    /// [`Loader`] and synthetic modules, and its exports are read with
    /// [`crate::Instance::export`] and called with [`crate::Instance::start_export`]
    Module,
    /// A module in TypeScript
    TypeScriptModule,
}

impl Source {
    /// A classic script.
    pub fn script(name: impl Into<String>, text: impl Into<String>) -> Source {
        Source {
            name: name.into(),
            text: text.into(),
            kind: SourceKind::Script,
        }
    }

    /// An ES module with key `name` (a policy module that exports `onRequest`). Setup loads
    /// it and the modules it imports, links and evaluates them; the snapshot holds the
    /// evaluated graph. The loader is not asked for `name` itself.
    pub fn module(name: impl Into<String>, text: impl Into<String>) -> Source {
        Source {
            name: name.into(),
            text: text.into(),
            kind: SourceKind::Module,
        }
    }

    /// [`Source::module`] in TypeScript.
    pub fn typescript_module(name: impl Into<String>, text: impl Into<String>) -> Source {
        Source {
            name: name.into(),
            text: text.into(),
            kind: SourceKind::TypeScriptModule,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn kind(&self) -> SourceKind {
        self.kind
    }
}

/// A host function: a global the scripts call, which the host answers by `id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostFn {
    id: u32,
    name: String,
    is_async: bool,
}

impl HostFn {
    /// A synchronous host function: a call stops the VM (`Step::HostCall`) until the host
    /// answers; the script gets the value or the exception at the call. For bounded work
    /// (parsing, logging).
    pub fn sync(id: u32, name: impl Into<String>) -> HostFn {
        HostFn {
            id,
            name: name.into(),
            is_async: false,
        }
    }

    /// An async host function: a call returns a promise at once and the script runs on;
    /// the host starts the work when the VM waits (`Step::Wait`) and its answer settles
    /// the promise. For I/O.
    pub fn asynchronous(id: u32, name: impl Into<String>) -> HostFn {
        HostFn {
            id,
            name: name.into(),
            is_async: true,
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_async(&self) -> bool {
        self.is_async
    }
}

/// Builds a [`Snapshot`]: host functions and data globals are defined first, then the
/// sources run in order, each to completion.
#[derive(Clone, Debug)]
pub struct Builder {
    host_fns: Vec<HostFn>,
    globals: Vec<(String, Data)>,
    modules: Vec<SyntheticModule>,
    loader: Option<SharedLoader>,
    sources: Vec<Source>,
    /// The setup probe's id ([`Builder::setup_probe`])
    probe: Option<u32>,
    frozen_builtins: bool,
    memory: usize,
    fuel: u64,
}

impl Default for Builder {
    fn default() -> Self {
        Builder {
            host_fns: Vec::new(),
            globals: Vec::new(),
            modules: Vec::new(),
            loader: None,
            sources: Vec::new(),
            probe: None,
            frozen_builtins: true,
            memory: 64 << 20,
            fuel: 1_000_000_000,
        }
    }
}

impl Builder {
    /// Defines a host function as a global (`name`, not enumerable).
    pub fn host_fn(mut self, f: HostFn) -> Builder {
        self.host_fns.push(f);
        self
    }

    /// Defines `f` (a sync host function) as the setup probe: the one host function a
    /// setup source may call. Setup answers it itself, with `true` when the VM has
    /// nothing queued at that moment: no job and no promise rejected without a handler.
    /// For setup code that runs an embedder's script once, in place of every call, only
    /// if that is the same thing: the script must leave no job behind that a call would
    /// have run later. In a call it is a host function like any other.
    pub fn setup_probe(mut self, f: HostFn) -> Builder {
        self.probe = Some(f.id);
        self.host_fns.push(f);
        self
    }

    /// Defines a global holding plain data (configuration for the scripts).
    pub fn global(mut self, name: impl Into<String>, value: Data) -> Builder {
        self.globals.push((name.into(), value));
        self
    }

    /// Defines a synthetic module (its exports host functions and data), which modules
    /// import by its key without the loader.
    pub fn module(mut self, m: SyntheticModule) -> Builder {
        self.modules.push(m);
        self
    }

    /// The loader of the modules that setup modules import, and of every `import()` in
    /// setup and in calls (answered inside [`crate::Instance::step`]). Without one, only
    /// synthetic modules and setup modules can be imported.
    pub fn loader(mut self, loader: impl Loader + 'static) -> Builder {
        self.loader = Some(SharedLoader(Arc::new(loader)));
        self
    }

    /// Runs `source` at setup, after the sources added before it.
    pub fn source(mut self, source: Source) -> Builder {
        self.sources.push(source);
        self
    }

    /// Frozen builtins (default on): the builtin objects behave as frozen, so scripts
    /// cannot patch `Array.prototype` and the like; assigning an inherited builtin
    /// property defines an own property instead (as with Node's
    /// `--frozen-intrinsics`). The global object stays writable.
    pub fn frozen_builtins(mut self, on: bool) -> Builder {
        self.frozen_builtins = on;
        self
    }

    /// The heap cap during setup in `bytes` (default 64 MiB).
    pub fn memory(mut self, bytes: usize) -> Builder {
        self.memory = bytes;
        self
    }

    /// The fuel budget of all sources together (default 10^9, about 4 s).
    pub fn fuel(mut self, fuel: u64) -> Builder {
        self.fuel = fuel;
        self
    }

    /// Runs the setup and takes the snapshot. Setup sources must not call host functions:
    /// the snapshot has no host to answer them ([`Error::Usage`]).
    #[cfg(feature = "raw-base")]
    pub fn build(self) -> Result<Snapshot, Error> {
        let opts = vm_options(self.memory, self.frozen_builtins);
        let vm = guard_vm(|| djs_prelude::new_vm(opts))?.map_err(|_| Error::OutOfMemory)?;
        self.finish(vm)
    }

    /// Runs the setup starting from this build's base image owned by the caller.
    pub fn build_with_base(self, base: Vec<u8>) -> Result<Snapshot, Error> {
        let opts = vm_options(self.memory, self.frozen_builtins);
        let vm = guard_vm(|| djs_prelude::new_vm_owned(base, opts, 0))?
            .map_err(|_| Error::OutOfMemory)?;
        self.finish(vm)
    }

    fn finish(self, mut vm: Vm) -> Result<Snapshot, Error> {
        let image = guard_vm(|| self.setup(&mut vm))??;
        Ok(Snapshot(Arc::new(Inner {
            image: Image::Held(Cow::Owned(image)),
            setup: self.setup_hash(),
            fingerprint: Default::default(),
            frozen_builtins: self.frozen_builtins,
            host_fns: self.host_fns,
            modules: self.modules,
            loader: self.loader,
        })))
    }

    /// A hash of what the setup makes the image from: the host functions and the
    /// probe, the globals, the synthetic modules, the sources, whether the builtins
    /// are frozen and the memory cap. A host keys stored snapshots
    /// ([`Snapshot::to_bytes`]) by it. The loader is not in it: what it answered during
    /// the setup is in the image.
    pub fn setup_hash(&self) -> u64 {
        let mut h = SetupHash(0xcbf2_9ce4_8422_2325);
        h.word(self.host_fns.len() as u64);
        for f in &self.host_fns {
            h.host_fn(f);
        }
        h.word(self.probe.map_or(u64::MAX, u64::from));
        h.word(self.globals.len() as u64);
        for (name, value) in &self.globals {
            h.bytes(name.as_bytes());
            h.bytes(&value.to_wire());
        }
        h.word(self.modules.len() as u64);
        for m in &self.modules {
            h.bytes(m.key.as_bytes());
            h.word(m.exports.len() as u64);
            for e in &m.exports {
                match e {
                    Export::Fn(f) => {
                        h.word(0);
                        h.host_fn(f);
                    }
                    Export::Data(name, value) => {
                        h.word(1);
                        h.bytes(name.as_bytes());
                        h.bytes(&value.to_wire());
                    }
                }
            }
        }
        h.word(self.sources.len() as u64);
        for s in &self.sources {
            h.word(s.kind as u64);
            h.bytes(s.name.as_bytes());
            h.bytes(s.text.as_bytes());
        }
        h.word(u64::from(self.frozen_builtins));
        h.word(self.memory as u64);
        h.0
    }

    fn setup(&self, vm: &mut Vm) -> Result<Vec<u8>, Error> {
        let oom = |_| Error::OutOfMemory;
        let reserved = self
            .host_fns
            .iter()
            .chain(self.modules.iter().flat_map(|m| {
                m.exports.iter().filter_map(|e| match e {
                    Export::Fn(f) => Some(f),
                    Export::Data(..) => None,
                })
            }))
            .find(|f| f.id == IMPORT_FN_ID);
        if let Some(f) = reserved {
            return Err(Error::Usage(format!(
                "host function {}: id {IMPORT_FN_ID} is reserved for import()",
                f.name
            )));
        }
        for f in &self.host_fns {
            let v = if f.is_async {
                vm.new_async_host_function(f.id, &f.name)
            } else {
                vm.new_host_function(f.id, &f.name)
            }
            .map_err(oom)?;
            vm.define_global(&f.name, v).map_err(oom)?;
        }
        for (name, data) in &self.globals {
            let v = vm.decode_wire(&data.to_wire()).map_err(wire_error)?;
            vm.define_global(name, v).map_err(oom)?;
        }
        for m in &self.modules {
            let mut values = Vec::with_capacity(m.exports.len());
            for e in &m.exports {
                values.push(match e {
                    Export::Fn(f) if f.is_async => {
                        vm.new_async_host_function(f.id, &f.name).map_err(oom)?
                    }
                    Export::Fn(f) => vm.new_host_function(f.id, &f.name).map_err(oom)?,
                    Export::Data(_, d) => to_raw(vm, &Value::Data(d))?,
                });
            }
            let exports: Vec<(&str, Raw)> = m
                .exports
                .iter()
                .zip(values)
                .map(|(e, v)| match e {
                    Export::Fn(f) => (f.name.as_str(), v),
                    Export::Data(n, _) => (n.as_str(), v),
                })
                .collect();
            if let Err(e) = vm.define_synthetic_module(&m.key, &exports) {
                return Err(Error::Usage(format!("module {}: {}", m.key, vm.display(e))));
            }
        }
        vm.set_dynamic_import(true)
            .map_err(|_| Error::OutOfMemory)?;
        let mut fuel = self.fuel;
        for s in &self.sources {
            if s.kind == SourceKind::Script {
                let f = vm
                    .compile(s.text.as_bytes(), &CompileOptions::script(&s.name))
                    .map_err(|e| Error::Syntax {
                        source: s.name.clone(),
                        message: e.to_string(),
                    })?;
                let this = Raw::object(vm.global());
                vm.call(f, this, &[])
                    .map_err(|e| Error::Usage(format!("{e:?}")))?;
            } else {
                let source = if s.kind == SourceKind::TypeScriptModule {
                    ModuleSource::typescript(s.text.clone())
                } else {
                    ModuleSource::js(s.text.clone())
                };
                let mut adapter = self.adapter(Some((&s.name, &source)));
                let key = vm
                    .load_module(&s.name, &mut adapter)
                    .map_err(|e| load_error(vm, &s.name, e))?;
                vm.evaluate_module(&key)
                    .map_err(|e| Error::Usage(format!("{e:?}")))?;
            }
            loop {
                let (st, used) = vm.run_metered(fuel);
                fuel = fuel.saturating_sub(used);
                match st {
                    Status::Done(v) => {
                        // A module's evaluation ends with its promise, rejected if it threw,
                        // still pending if its top-level await waits on nothing.
                        match vm.promise_state(v) {
                            Some(Some(Err(e))) => {
                                vm.mark_promise_handled(v);
                                return Err(exception(vm, e));
                            }
                            Some(None) => return Err(Error::NeverSettles),
                            _ => {}
                        }
                        break;
                    }
                    Status::Threw(e) => return Err(exception(vm, e)),
                    Status::OutOfFuel if fuel == 0 => {
                        vm.abort();
                        return Err(Error::OutOfFuel { budget: self.fuel });
                    }
                    Status::OutOfFuel => {}
                    Status::HostOutOfMemory => return Err(Error::OutOfMemory),
                    Status::HostCall { fn_id, call_id } if self.probe == Some(fn_id) => {
                        let quiet = Raw::bool(vm.quiet());
                        vm.resolve_host_call(call_id, Ok(quiet))
                            .map_err(|e| Error::Usage(format!("{e:?}")))?;
                    }
                    Status::HostCall { fn_id, .. } => {
                        vm.abort();
                        return Err(Error::Usage(format!(
                            "{} called host function {fn_id} during setup",
                            s.name
                        )));
                    }
                    Status::Idle => {
                        // Only `import()`s can be answered here.
                        let calls = vm.new_host_calls();
                        let none = calls.is_empty();
                        let rest = answer_imports(vm, &mut self.adapter(None), calls)?;
                        if none || !rest.is_empty() {
                            vm.abort();
                            return Err(Error::Usage(format!(
                                "{} left async host calls pending during setup",
                                s.name
                            )));
                        }
                    }
                }
            }
        }
        // What every call writes (registers, stack, queues) goes last in the image:
        // instances note their writes below it only (`Vm::track_image`).
        vm.move_interp_to_end().map_err(oom)?;
        // Everything the setup left is old from now on: collections during calls leave it
        // alone.
        vm.seal().map_err(oom)?;
        vm.image();
        let mut heap = vm.take_heap();
        if cfg!(target_arch = "wasm32") {
            heap.shrink_to_fit();
        }
        Ok(heap)
    }
}

impl Builder {
    fn adapter<'a>(&'a self, entry: Option<(&'a str, &'a ModuleSource)>) -> Adapter<'a> {
        Adapter {
            loader: self.loader.as_ref().map(|l| &*l.0),
            synthetic: &self.modules,
            entry,
        }
    }
}

/// A module graph that did not load: a syntax or link error (a SyntaxError), or the
/// loader's.
pub(crate) fn load_error(vm: &mut Vm, name: &str, e: Raw) -> Error {
    let message = vm.display(e);
    if message.starts_with("SyntaxError") {
        Error::Syntax {
            source: name.to_owned(),
            message,
        }
    } else {
        Error::Load {
            module: name.to_owned(),
            message,
        }
    }
}

/// The options of every VM of a snapshot: reaching the heap cap is never catchable.
pub(crate) fn vm_options(memory: usize, frozen_builtins: bool) -> VmOptions {
    VmOptions {
        memory_limit: memory,
        frozen_builtins,
        exec: ExecOptions {
            fatal_out_of_memory: true,
            ..ExecOptions::default()
        },
        ..VmOptions::default()
    }
}

/// What a native instance's arena has beyond its image before a call allocates: one arena
/// page (64 KiB). A call that allocates less never moves the arena; more than this
/// measured no better for short calls and cost the allocator more per instance.
pub(crate) const IMAGE_ROOM: usize = 64 << 10;

/// [`crate::park::hash_words`] over the parts of a setup, each with its length.
struct SetupHash(u64);

impl SetupHash {
    fn word(&mut self, w: u64) {
        self.0 = crate::park::hash_words(self.0, &w.to_le_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0 = crate::park::hash_words(self.0, bytes);
    }

    fn host_fn(&mut self, f: &HostFn) {
        self.word(u64::from(f.id));
        self.bytes(f.name.as_bytes());
        self.word(u64::from(f.is_async));
    }
}

/// The first bytes of [`Snapshot::to_bytes`].
const MAGIC: &[u8; 8] = b"djssnap1";
/// Where the image starts in [`Snapshot::to_bytes`]: after the magic, the setup's hash
/// and the fingerprint.
const IMAGE_AT: usize = MAGIC.len() + 16;

/// Reads a snapshot's bytes ([`Snapshot::to_bytes`]) from the host store that keeps them.
pub type StoreLoad = Arc<dyn Fn() -> Option<Vec<u8>> + Send + Sync>;

/// Where a snapshot's image is.
enum Image {
    Held(Cow<'static, [u8]>),
    /// In a host store, as [`Snapshot::to_bytes`]: read for each use.
    Stored {
        len: usize,
        fingerprint: u64,
        load: StoreLoad,
    },
}

/// A snapshot's image for one use.
pub(crate) enum Loaded<'a> {
    Held(&'a [u8]),
    /// The bytes of [`Snapshot::to_bytes`] read from the store.
    Framed(Vec<u8>),
}

impl std::ops::Deref for Loaded<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Loaded::Held(image) => image,
            Loaded::Framed(bytes) => &bytes[IMAGE_AT..],
        }
    }
}

fn not_this_setup(why: &str) -> Error {
    Error::Usage(format!("not a snapshot of this setup: {why}"))
}

/// The setup hash, the stored fingerprint and the image of [`Snapshot::to_bytes`] for
/// `builder`.
fn framed<'a>(builder: &Builder, bytes: &'a [u8]) -> Result<(u64, u64, &'a [u8]), Error> {
    let word = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
    };
    let head = MAGIC.len();
    if bytes.get(..head) != Some(MAGIC) {
        return Err(not_this_setup("not snapshot bytes"));
    }
    let setup = builder.setup_hash();
    if word(head) != Some(setup) {
        return Err(not_this_setup("another setup"));
    }
    let fingerprint = word(head + 8).ok_or_else(|| not_this_setup("truncated"))?;
    let image = bytes
        .get(head + 16..)
        .ok_or_else(|| not_this_setup("truncated"))?;
    Ok((setup, fingerprint, image))
}

/// A compiled setup: the image of a VM after the host's host functions, globals and setup
/// sources, from which [`Instance`]s start. Cheap to clone (shared), `Send` and `Sync`.
/// A host that starts often (a wasm instance per request) stores the image
/// ([`Snapshot::to_bytes`]) and loads it ([`Snapshot::from_bytes`]) in place of running
/// the setup again.
#[derive(Clone)]
pub struct Snapshot(Arc<Inner>);

struct Inner {
    image: Image,
    /// [`Builder::setup_hash`] of the builder it comes from.
    setup: u64,
    fingerprint: crate::park::Fingerprint,
    frozen_builtins: bool,
    host_fns: Vec<HostFn>,
    modules: Vec<SyntheticModule>,
    loader: Option<SharedLoader>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("image_len", &self.image_len())
            .field("host_fns", &self.0.host_fns)
            .finish()
    }
}

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<Snapshot>();
};

impl Snapshot {
    pub fn builder() -> Builder {
        Builder::default()
    }

    /// The snapshot as bytes, for a host that stores it or hands it to another
    /// instance of itself: [`Snapshot::from_bytes`] with a builder of the same setup
    /// makes the snapshot again without compiling or running anything. The image with
    /// its fingerprint ([`Snapshot::fingerprint`]) and the setup's hash
    /// ([`Builder::setup_hash`]).
    pub fn to_bytes(&self) -> Vec<u8> {
        let image = match self.image() {
            Ok(Loaded::Framed(bytes)) => return bytes,
            Ok(image) => image,
            // A stored image that is gone or changed: no bytes another instance could load.
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::with_capacity(IMAGE_AT + image.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.0.setup.to_le_bytes());
        out.extend_from_slice(&self.fingerprint().to_le_bytes());
        out.extend_from_slice(&image);
        out
    }

    /// The snapshot of [`Snapshot::to_bytes`], for `builder`: the one that built it, set
    /// up again (the same host functions, globals, modules and sources, which the bytes
    /// do not hold, and the loader it had). The setup does not run. Bytes of another
    /// setup, of another build of djs or damaged ones are [`Error::Usage`]: the image is
    /// compared with its fingerprint and verified cell by cell, since it comes from
    /// storage; the host then builds the snapshot.
    pub fn from_bytes(builder: Builder, bytes: &[u8]) -> Result<Snapshot, Error> {
        let (setup, stored, image) = framed(&builder, bytes)?;
        let fingerprint = crate::park::image_fingerprint(image);
        if stored != fingerprint {
            return Err(not_this_setup("the image is damaged"));
        }
        let opts = vm_options(builder.memory, builder.frozen_builtins);
        let copy = image.to_vec();
        guard_vm(|| Vm::from_bytes(copy, opts))?.map_err(|e| match e {
            djs_core::heap::LoadError::TooLarge => Error::OutOfMemory,
            e => Error::Usage(format!("cannot load the snapshot: {e:?}")),
        })?;
        Ok(Snapshot(Arc::new(Inner {
            image: Image::Held(Cow::Owned(image.to_vec())),
            setup,
            fingerprint: fingerprint.into(),
            frozen_builtins: builder.frozen_builtins,
            host_fns: builder.host_fns,
            modules: builder.modules,
            loader: builder.loader,
        })))
    }

    /// [`Snapshot::from_bytes`] for `bytes` a host store keeps ([`Snapshot::to_bytes`]),
    /// which `load` reads again: the snapshot holds only the image's length and
    /// fingerprint, and each instance, reset or park loads the image, checks it against
    /// the fingerprint and drops it. For a host that keeps the bytes outside this heap (a
    /// WebAssembly host's JavaScript), so that the heap does not hold a second copy of the
    /// image beside every instance's own.
    pub fn from_store(
        mut builder: Builder,
        mut bytes: Vec<u8>,
        load: StoreLoad,
    ) -> Result<Snapshot, Error> {
        let (setup, stored, image) = framed(&builder, &bytes)?;
        builder.sources.clear();
        builder.sources.shrink_to_fit();
        builder.globals.clear();
        builder.globals.shrink_to_fit();
        let fingerprint = crate::park::image_fingerprint(image);
        if stored != fingerprint {
            return Err(not_this_setup("the image is damaged"));
        }
        let len = image.len();
        let opts = vm_options(builder.memory, builder.frozen_builtins);
        bytes.copy_within(IMAGE_AT.., 0);
        bytes.truncate(len);
        guard_vm(|| Vm::from_bytes(bytes, opts))?.map_err(|e| match e {
            djs_core::heap::LoadError::TooLarge => Error::OutOfMemory,
            e => Error::Usage(format!("cannot load the snapshot: {e:?}")),
        })?;
        Ok(Snapshot(Arc::new(Inner {
            image: Image::Stored {
                len,
                fingerprint,
                load,
            },
            setup,
            fingerprint: fingerprint.into(),
            frozen_builtins: builder.frozen_builtins,
            host_fns: builder.host_fns,
            modules: builder.modules,
            loader: builder.loader,
        })))
    }

    /// This snapshot with its image left to a host store that `load` reads, as
    /// [`Snapshot::from_store`] makes one: for a host that just stored [`Snapshot::to_bytes`].
    /// The image is not loaded or checked here; each use checks it against this image's
    /// fingerprint.
    pub fn stored(&self, load: StoreLoad) -> Snapshot {
        let len = self.image_len();
        let fingerprint = self.fingerprint();
        Snapshot(Arc::new(Inner {
            image: Image::Stored {
                len,
                fingerprint,
                load,
            },
            setup: self.0.setup,
            fingerprint: fingerprint.into(),
            frozen_builtins: self.0.frozen_builtins,
            host_fns: self.0.host_fns.clone(),
            modules: self.0.modules.clone(),
            loader: self.0.loader.clone(),
        }))
    }

    /// [`Snapshot::from_bytes`] for bytes this build of djs made at build time and embeds
    /// (`include_bytes!` of a build script's output): the image is borrowed, not copied, and
    /// only its frame, the setup's hash and the image's dependency descriptor are checked,
    /// as for djs-prelude's base image. The stored fingerprint is taken as it is.
    pub fn from_static(builder: Builder, bytes: &'static [u8]) -> Result<Snapshot, Error> {
        let (setup, fingerprint, image) = framed(&builder, bytes)?;
        let deps = ImageDeps::of(image).ok_or_else(|| not_this_setup("not a heap image"))?;
        if let Some((dep, found, expected)) = deps.first_difference(&IMAGE_DEPS) {
            return Err(not_this_setup(&format!(
                "the image is from a djs with another {} (image: {}; this build: {})",
                dep.name(),
                dep.show(found),
                dep.show(expected)
            )));
        }
        Ok(Snapshot(Arc::new(Inner {
            image: Image::Held(Cow::Borrowed(image)),
            setup,
            fingerprint: fingerprint.into(),
            frozen_builtins: builder.frozen_builtins,
            host_fns: builder.host_fns,
            modules: builder.modules,
            loader: builder.loader,
        })))
    }

    /// The snapshot of an instance of this one after `prepare` ran on it, collected and
    /// sealed as [`Builder::build`] leaves an image, with `key` added to the setup's hash:
    /// for a host whose setup has a part of its own per use (globals for one tool set) on
    /// top of a shared image, so that the part runs once and not in every call.
    pub fn derive(
        &self,
        key: &[u8],
        limits: Limits,
        prepare: impl FnOnce(&mut Instance) -> Result<(), Error>,
    ) -> Result<Snapshot, Error> {
        let mut instance = self.instantiate(limits)?;
        prepare(&mut instance)?;
        instance.clear_call()?;
        let image = instance.guard(|vm| -> Result<Vec<u8>, Error> {
            vm.move_interp_to_end().map_err(|_| Error::OutOfMemory)?;
            vm.seal().map_err(|_| Error::OutOfMemory)?;
            vm.image();
            let mut heap = vm.take_heap();
            if cfg!(target_arch = "wasm32") {
                heap.shrink_to_fit();
            }
            Ok(heap)
        })??;
        let mut setup = SetupHash(self.0.setup);
        setup.bytes(key);
        Ok(Snapshot(Arc::new(Inner {
            image: Image::Held(Cow::Owned(image)),
            setup: setup.0,
            fingerprint: Default::default(),
            frozen_builtins: self.0.frozen_builtins,
            host_fns: self.0.host_fns.clone(),
            modules: self.0.modules.clone(),
            loader: self.0.loader.clone(),
        })))
    }

    /// A new VM in the snapshot's state. Copies the image (no compile, no setup run).
    pub fn instantiate(&self, limits: Limits) -> Result<Instance, Error> {
        Instance::new(self.clone(), limits)
    }

    /// The image's size in `bytes`: what each instance copies.
    pub fn image_len(&self) -> usize {
        match &self.0.image {
            Image::Held(image) => image.len(),
            Image::Stored { len, .. } => *len,
        }
    }

    pub fn is_stored(&self) -> bool {
        matches!(self.0.image, Image::Stored { .. })
    }

    /// The host functions, as declared.
    pub fn host_fns(&self) -> &[HostFn] {
        &self.0.host_fns
    }

    /// The synthetic modules, as declared.
    pub fn modules(&self) -> &[SyntheticModule] {
        &self.0.modules
    }

    /// The loader of `import()` in calls.
    pub(crate) fn adapter(&self) -> Adapter<'_> {
        Adapter {
            loader: self.0.loader.as_ref().map(|l| &*l.0),
            synthetic: &self.0.modules,
            entry: None,
        }
    }

    /// The image: borrowed when the snapshot holds it, else loaded from its store and
    /// checked against its fingerprint.
    pub(crate) fn image(&self) -> Result<Loaded<'_>, Error> {
        match &self.0.image {
            Image::Held(image) => Ok(Loaded::Held(image)),
            Image::Stored {
                len,
                fingerprint,
                load,
            } => {
                let bytes =
                    load().ok_or_else(|| Error::Usage("the stored snapshot is gone".into()))?;
                let image = bytes
                    .get(..MAGIC.len())
                    .filter(|magic| *magic == MAGIC)
                    .and(bytes.get(IMAGE_AT..))
                    .filter(|image| image.len() == *len)
                    .ok_or_else(|| Error::Usage("the stored snapshot changed".into()))?;
                if crate::park::image_fingerprint(image) != *fingerprint {
                    return Err(Error::Usage("the stored snapshot changed".into()));
                }
                Ok(Loaded::Framed(bytes))
            }
        }
    }

    pub(crate) fn frozen_builtins(&self) -> bool {
        self.0.frozen_builtins
    }

    /// Whether `other` is this snapshot (a clone of it): the same image.
    pub(crate) fn same_image(&self, other: &Snapshot) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn fingerprint_cell(&self) -> &crate::park::Fingerprint {
        &self.0.fingerprint
    }

    /// A buffer of the image with room for the heap to start growing in. A native
    /// allocator moves a block that grows (a copy of the whole arena), so there the
    /// buffer has [`IMAGE_ROOM`] more than the image.
    pub(crate) fn image_buffer(&self, memory: usize) -> Result<Vec<u8>, Error> {
        let room = if cfg!(target_arch = "wasm32") {
            256 << 10
        } else {
            IMAGE_ROOM
        };
        match self.image()? {
            Loaded::Framed(mut bytes) => {
                let len = bytes.len() - IMAGE_AT;
                bytes.copy_within(IMAGE_AT.., 0);
                bytes.truncate(len);
                let cap = Heap::image_capacity(len + room, memory);
                if cap > bytes.capacity() {
                    bytes
                        .try_reserve_exact(cap - bytes.len())
                        .map_err(|_| Error::OutOfMemory)?;
                }
                Ok(bytes)
            }
            Loaded::Held(image) => {
                let mut v = Vec::with_capacity(Heap::image_capacity(image.len() + room, memory));
                v.extend_from_slice(image);
                Ok(v)
            }
        }
    }
}
