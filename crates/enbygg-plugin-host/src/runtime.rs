//! Where plugin code runs: compiled in ([`native`]) or in the WebAssembly sandbox ([`Wasm`]).
//! Both look the same to the runner: an envelope in, actions out, or an error when the plugin
//! crashed.

use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use enbygg_plugin::{Action, Envelope, Manifest, Plugin, dispatch};

/// One running copy of a plugin.
pub trait Instance: Send {
    /// Handle one event. `Err` means the plugin crashed (panicked, trapped, ran out of fuel or
    /// memory); the runner then restarts it from a fresh instance.
    fn handle(&mut self, envelope: Envelope) -> Result<Vec<Action>, String>;
}

/// Makes instances of one plugin.
pub trait Factory: Send + Sync {
    fn manifest(&self) -> &Manifest;
    fn create(&self) -> Result<Box<dyn Instance>, String>;
}

/// A plugin compiled into enbygg.
pub fn native<P: Plugin + Send>() -> Arc<dyn Factory> {
    Arc::new(NativeFactory::<P> {
        manifest: P::manifest(),
        _p: PhantomData,
    })
}

struct NativeFactory<P> {
    manifest: Manifest,
    _p: PhantomData<fn() -> P>,
}

impl<P: Plugin + Send> Factory for NativeFactory<P> {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn create(&self) -> Result<Box<dyn Instance>, String> {
        Ok(Box::new(NativeInstance(P::default())))
    }
}

struct NativeInstance<P>(P);

impl<P: Plugin + Send> Instance for NativeInstance<P> {
    fn handle(&mut self, envelope: Envelope) -> Result<Vec<Action>, String> {
        let plugin = &mut self.0;
        catch_unwind(AssertUnwindSafe(|| {
            dispatch(plugin, envelope.now_ms, envelope.event)
        }))
        .map_err(|p| {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            format!("panicked: {msg}")
        })
    }
}

#[cfg(feature = "wasm")]
pub use wasm::Wasm;

#[cfg(feature = "wasm")]
mod wasm {
    use super::*;
    use wasmi::{
        Caller, Config, Engine, Extern, Linker, Memory, Module, Store, StoreLimits,
        StoreLimitsBuilder, TypedFunc,
    };

    /// Instructions one event may take. Generous for parsing, fatal for an endless loop.
    const FUEL_PER_EVENT: u64 = 200_000_000;
    /// Linear memory one plugin may use.
    const MEMORY_LIMIT: usize = 32 * 1024 * 1024;
    /// Largest reply a plugin may return per event.
    const MAX_OUTPUT: usize = 8 * 1024 * 1024;

    struct State {
        limits: StoreLimits,
    }

    /// A plugin loaded from a `.wasm` file, run in wasmi with a fuel and memory budget. It can
    /// only reach the outside world through the actions it returns.
    pub struct Wasm {
        engine: Engine,
        module: Module,
        manifest: Manifest,
    }

    impl Wasm {
        pub fn load(bytes: &[u8]) -> Result<Self, String> {
            let mut config = Config::default();
            config.consume_fuel(true);
            let engine = Engine::new(&config);
            let module =
                Module::new(&engine, bytes).map_err(|e| format!("not a valid plugin: {e}"))?;
            let mut this = Self {
                engine,
                module,
                manifest: Manifest::new("", "", ""),
            };
            let mut probe = this.instance()?;
            let abi: u32 = probe.call0("enbygg_abi")?;
            if abi != enbygg_plugin::ABI_VERSION {
                return Err(format!(
                    "built for plugin ABI {abi}; this enbygg speaks {}",
                    enbygg_plugin::ABI_VERSION
                ));
            }
            let packed: u64 = probe.call0("enbygg_manifest")?;
            let bytes = probe.take_output(packed)?;
            this.manifest =
                serde_json::from_slice(&bytes).map_err(|e| format!("bad manifest: {e}"))?;
            Ok(this)
        }

        fn instance(&self) -> Result<WasmInstance, String> {
            let mut store = Store::new(
                &self.engine,
                State {
                    limits: StoreLimitsBuilder::new()
                        .memory_size(MEMORY_LIMIT)
                        .instances(1)
                        .build(),
                },
            );
            store.limiter(|s| &mut s.limits);
            let mut linker = Linker::<State>::new(&self.engine);
            linker
                .func_wrap(
                    "enbygg",
                    "random",
                    |mut caller: Caller<'_, State>,
                     ptr: u32,
                     len: u32|
                     -> Result<(), wasmi::Error> {
                        if len > 4096 {
                            return Err(wasmi::Error::new("enbygg.random: at most 4096 bytes"));
                        }
                        let mut buf = vec![0u8; len as usize];
                        getrandom::fill(&mut buf)
                            .map_err(|e| wasmi::Error::new(format!("no randomness: {e}")))?;
                        let mem = caller
                            .get_export("memory")
                            .and_then(Extern::into_memory)
                            .ok_or_else(|| wasmi::Error::new("plugin exports no memory"))?;
                        mem.write(&mut caller, ptr as usize, &buf)
                            .map_err(|e| wasmi::Error::new(e.to_string()))
                    },
                )
                .map_err(|e| e.to_string())?;
            store.set_fuel(FUEL_PER_EVENT).map_err(|e| e.to_string())?;
            let instance = linker
                .instantiate_and_start(&mut store, &self.module)
                .map_err(|e| format!("could not start: {e}"))?;
            let memory = instance
                .get_memory(&store, "memory")
                .ok_or("the plugin exports no memory")?;
            let f = |name: &str| {
                format!(
                    "the plugin does not export {name}: is it built with enbygg_plugin::export!?"
                )
            };
            Ok(WasmInstance {
                alloc: instance
                    .get_typed_func(&store, "enbygg_alloc")
                    .map_err(|_| f("enbygg_alloc"))?,
                free: instance
                    .get_typed_func(&store, "enbygg_free")
                    .map_err(|_| f("enbygg_free"))?,
                handle: instance
                    .get_typed_func(&store, "enbygg_handle")
                    .map_err(|_| f("enbygg_handle"))?,
                instance,
                memory,
                store,
            })
        }
    }

    impl Factory for Wasm {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }

        fn create(&self) -> Result<Box<dyn Instance>, String> {
            Ok(Box::new(self.instance()?))
        }
    }

    struct WasmInstance {
        store: Store<State>,
        instance: wasmi::Instance,
        memory: Memory,
        alloc: TypedFunc<u32, u32>,
        free: TypedFunc<(u32, u32), ()>,
        handle: TypedFunc<(u32, u32), u64>,
    }

    impl WasmInstance {
        fn call0<R: wasmi::WasmResults>(&mut self, name: &str) -> Result<R, String> {
            let f = self
                .instance
                .get_typed_func::<(), R>(&self.store, name)
                .map_err(|_| format!("the plugin does not export {name}"))?;
            f.call(&mut self.store, ()).map_err(|e| e.to_string())
        }

        /// Read and free a buffer the plugin returned as `ptr << 32 | len`.
        fn take_output(&mut self, packed: u64) -> Result<Vec<u8>, String> {
            let ptr = (packed >> 32) as u32;
            let len = (packed & 0xffff_ffff) as u32;
            if len as usize > MAX_OUTPUT {
                return Err(format!("returned {len} bytes, more than allowed"));
            }
            let mut out = vec![0u8; len as usize];
            self.memory
                .read(&self.store, ptr as usize, &mut out)
                .map_err(|e| format!("returned a bad buffer: {e}"))?;
            self.free
                .call(&mut self.store, (ptr, len))
                .map_err(|e| e.to_string())?;
            Ok(out)
        }
    }

    impl Instance for WasmInstance {
        fn handle(&mut self, envelope: Envelope) -> Result<Vec<Action>, String> {
            let input = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
            let len = u32::try_from(input.len()).map_err(|_| "event too large".to_string())?;
            self.store
                .set_fuel(FUEL_PER_EVENT)
                .map_err(|e| e.to_string())?;
            let ptr = self
                .alloc
                .call(&mut self.store, len)
                .map_err(|e| e.to_string())?;
            self.memory
                .write(&mut self.store, ptr as usize, &input)
                .map_err(|e| e.to_string())?;
            let packed = self
                .handle
                .call(&mut self.store, (ptr, len))
                .map_err(|e| format!("trapped: {e}"))?;
            let out = self.take_output(packed)?;
            serde_json::from_slice(&out).map_err(|e| format!("returned unreadable actions: {e}"))
        }
    }
}
