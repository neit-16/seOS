//! the specification tests' engine side for `/bin/aot` (Wasmtime, `spec.rs`). The
//! file's valid modules are one component (`all.aot`, one code region), each exported as
//! `m<N>`; each is instantiated on its own, as a core module, in one store.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::ptr::NonNull;

use wasmtime::component::Component;
use wasmtime::{
    AnyRef, Engine, ExternRef, Global, GlobalType, Instance, Linker, Memory, MemoryType, Module,
    Mutability, Ref, RefType, Rooted, Store, StoreLimits, StoreLimitsBuilder, Table, TableType,
    ThrownException, Trap, V128, ValType,
};

use crate::spec::{self, Fail, Val};
use crate::{STACK, on_stack};

pub(crate) struct Aot {
    store: Store<StoreLimits>,
    linker: Linker<StoreLimits>,
    modules: BTreeMap<usize, Module>,
    instances: BTreeMap<usize, Instance>,
    stack: libos::Scratch,
}

impl Aot {
    /// `/bin/aot`'s engine and limits, the modules of `dir/all.aot`, and `spectest`.
    pub(crate) fn new(dir: &str) -> Result<Aot, String> {
        let mut config = crate::config();
        config.memory_reservation_for_growth(0);
        let engine = Engine::new(&config).map_err(|e| e.to_string())?;
        let mut modules = BTreeMap::new();
        let path = format!("{dir}/all.aot");
        // A file whose modules Wasmtime refused all has none.
        if libos::fs::metadata(&path).is_ok() {
            let code = crate::load(&path)?;
            // SAFETY: as in `run`: sealed by `init` after its signature was checked.
            let component = unsafe { Component::deserialize_raw(&engine, NonNull::from(code)) }
                .map_err(|e| format!("{path}: {e}"))?;
            let mut cstore = Store::new(&engine, ());
            cstore.set_fuel(u64::MAX).map_err(|e| e.to_string())?;
            let ci = wasmtime::component::Linker::<()>::new(&engine)
                .instantiate(&mut cstore, &component)
                .map_err(|e| format!("{path}: {e}"))?;
            let names: Vec<String> = component
                .component_type()
                .exports(&engine)
                .map(|(n, _)| String::from(n))
                .collect();
            for n in names {
                if let (Some(m), Some(module)) = (
                    n.strip_prefix('m').and_then(|m| m.parse::<usize>().ok()),
                    ci.get_module(&mut cstore, n.as_str()),
                ) {
                    modules.insert(m, module);
                }
            }
        }
        let limits = StoreLimitsBuilder::new()
            .memory_size(spec::MEMORY_MIB << 20)
            .table_elements(1 << 20)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|s| s);
        store.set_fuel(u64::MAX).map_err(|e| e.to_string())?;
        let mut linker = Linker::new(&engine);
        linker.allow_shadowing(true);
        let e = |e: wasmtime::Error| e.to_string();
        linker.func_wrap("spectest", "print", || {}).map_err(e)?;
        linker
            .func_wrap("spectest", "print_i32", |_: i32| {})
            .map_err(e)?;
        linker
            .func_wrap("spectest", "print_i64", |_: i64| {})
            .map_err(e)?;
        linker
            .func_wrap("spectest", "print_f32", |_: f32| {})
            .map_err(e)?;
        linker
            .func_wrap("spectest", "print_f64", |_: f64| {})
            .map_err(e)?;
        linker
            .func_wrap("spectest", "print_i32_f32", |_: i32, _: f32| {})
            .map_err(e)?;
        linker
            .func_wrap("spectest", "print_f64_f64", |_: f64, _: f64| {})
            .map_err(e)?;
        for (n, t, v) in [
            ("global_i32", ValType::I32, wasmtime::Val::I32(666)),
            ("global_i64", ValType::I64, wasmtime::Val::I64(666)),
            (
                "global_f32",
                ValType::F32,
                wasmtime::Val::F32(666.6f32.to_bits()),
            ),
            (
                "global_f64",
                ValType::F64,
                wasmtime::Val::F64(666.6f64.to_bits()),
            ),
        ] {
            let g = Global::new(&mut store, GlobalType::new(t, Mutability::Const), v).map_err(e)?;
            linker.define(&store, "spectest", n, g).map_err(e)?;
        }
        let table = Table::new(
            &mut store,
            TableType::new(RefType::FUNCREF, 10, Some(20)).map_err(e)?,
            Ref::Func(None),
        )
        .map_err(e)?;
        linker
            .define(&store, "spectest", "table", table)
            .map_err(e)?;
        // memory64's tests import a table of 64-bit indices too (wasmi has no memory64 here).
        let table64 = Table::new(
            &mut store,
            TableType::new64(RefType::FUNCREF, 10, Some(20)).map_err(e)?,
            Ref::Func(None),
        )
        .map_err(e)?;
        linker
            .define(&store, "spectest", "table64", table64)
            .map_err(e)?;
        let memory = Memory::new(&mut store, MemoryType::new(1, Some(2)).map_err(e)?).map_err(e)?;
        linker
            .define(&store, "spectest", "memory", memory)
            .map_err(e)?;
        Ok(Aot {
            store,
            linker,
            modules,
            instances: BTreeMap::new(),
            stack: libos::Scratch::new(STACK).map_err(|e| format!("stack: {e:?}"))?,
        })
    }

    fn instance(&self, i: usize) -> Result<Instance, Fail> {
        self.instances
            .get(&i)
            .copied()
            .ok_or_else(|| Fail::Other(format!("no instance {i}")))
    }
}

/// A number as an `externref`.
fn extern_ref(store: &mut Store<StoreLimits>, n: u32) -> Result<Rooted<ExternRef>, Fail> {
    ExternRef::new(store, n).map_err(|e| Fail::Other(format!("{e}")))
}

fn to_wasmtime(store: &mut Store<StoreLimits>, v: Val) -> Result<wasmtime::Val, Fail> {
    Ok(match v {
        Val::I32(x) => wasmtime::Val::I32(x as i32),
        Val::I64(x) => wasmtime::Val::I64(x as i64),
        Val::F32(x) => wasmtime::Val::F32(x),
        Val::F64(x) => wasmtime::Val::F64(x),
        Val::V128(x) => wasmtime::Val::V128(V128::from(x)),
        Val::NullFunc => wasmtime::Val::FuncRef(None),
        Val::NullExtern => wasmtime::Val::ExternRef(None),
        Val::NullAny => wasmtime::Val::AnyRef(None),
        Val::NullExn => wasmtime::Val::ExnRef(None),
        Val::Extern(n) => wasmtime::Val::ExternRef(Some(extern_ref(store, n)?)),
        Val::Host(n) => {
            let r = extern_ref(store, n)?;
            let any =
                AnyRef::convert_extern(&mut *store, r).map_err(|e| Fail::Other(format!("{e}")))?;
            wasmtime::Val::AnyRef(Some(any))
        }
        _ => return Err(Fail::NoType(format!("{v:?}"))),
    })
}

/// The number an `externref` holds, if it holds one.
fn number(store: &mut Store<StoreLimits>, r: &Rooted<ExternRef>) -> Option<u32> {
    r.data(&*store)
        .ok()
        .flatten()
        .and_then(|d| d.downcast_ref::<u32>().copied())
}

fn from_wasmtime(store: &mut Store<StoreLimits>, v: &wasmtime::Val) -> Val {
    match v {
        wasmtime::Val::I32(x) => Val::I32(*x as u32),
        wasmtime::Val::I64(x) => Val::I64(*x as u64),
        wasmtime::Val::F32(x) => Val::F32(*x),
        wasmtime::Val::F64(x) => Val::F64(*x),
        wasmtime::Val::V128(x) => Val::V128(x.as_u128()),
        wasmtime::Val::FuncRef(None) => Val::NullFunc,
        wasmtime::Val::FuncRef(Some(_)) => Val::Func,
        wasmtime::Val::ExternRef(None) => Val::NullExtern,
        wasmtime::Val::ExternRef(Some(r)) => number(store, r).map_or(Val::ExternOther, Val::Extern),
        wasmtime::Val::AnyRef(None) => Val::NullAny,
        wasmtime::Val::AnyRef(Some(r)) => {
            let is = |f: fn(&AnyRef, &Store<StoreLimits>) -> wasmtime::Result<bool>,
                      s: &Store<StoreLimits>| { f(r, s).unwrap_or(false) };
            if is(|r, s| r.is_i31(s), store) {
                Val::I31
            } else if is(|r, s| r.is_struct(s), store) {
                Val::Struct
            } else if is(|r, s| r.is_array(s), store) {
                Val::Array
            } else {
                match ExternRef::convert_any(&mut *store, *r) {
                    Ok(e) => number(store, &e).map_or(Val::Any, Val::Host),
                    Err(_) => Val::Any,
                }
            }
        }
        wasmtime::Val::ExnRef(None) => Val::NullExn,
        _ => Val::Other,
    }
}

fn fail(e: wasmtime::Error) -> Fail {
    if e.is::<ThrownException>() {
        return Fail::Exception;
    }
    match e.downcast_ref::<Trap>() {
        Some(Trap::StackOverflow) => Fail::Exhausted,
        Some(t) => Fail::Trap(t.to_string()),
        None => Fail::Other(format!("{e}")),
    }
}

impl spec::Engine for Aot {
    /// `config()`'s: Wasmtime 51's defaults built with `gc` (GC, exceptions, function
    /// references, custom page sizes) and without `threads` (no threads or stack switching).
    const SUPPORTS: &'static [&'static str] = &[
        "mutable-global",
        "saturating-float-to-int",
        "sign-extension",
        "multi-value",
        "bulk-memory",
        "bulk-memory-opt",
        "reference-types",
        "call-indirect-overlong",
        "simd",
        "relaxed-simd",
        "tail-call",
        "extended-const",
        "multi-memory",
        "memory64",
        "gc-types",
        "gc",
        "function-references",
        "exceptions",
        "custom-page-sizes",
        "wide-arithmetic",
    ];
    const ON_HOST: bool = true;

    fn load(&mut self, m: usize, _bytes: &[u8]) -> Result<(), String> {
        if self.modules.contains_key(&m) {
            Ok(())
        } else {
            Err(String::from("not in all.aot"))
        }
    }

    fn instantiate(&mut self, i: usize, m: usize) -> Result<(), Fail> {
        let module = self.modules[&m].clone();
        let (store, linker) = (&mut self.store, &self.linker);
        let mut made = None;
        on_stack(self.stack.bytes(), || {
            made = Some(linker.instantiate(&mut *store, &module))
        });
        let instance = made.unwrap().map_err(|e| match e.downcast_ref::<Trap>() {
            Some(_) => fail(e),
            None => Fail::Link(format!("{e}")),
        })?;
        self.instances.insert(i, instance);
        Ok(())
    }

    fn register(&mut self, i: usize, name: &str) -> Result<(), String> {
        let instance = self.instance(i).map_err(|_| format!("no instance {i}"))?;
        self.linker
            .instance(&mut self.store, name, instance)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    fn call(&mut self, i: usize, name: &str, args: &[Val]) -> Result<Vec<Val>, Fail> {
        let instance = self.instance(i)?;
        let f = instance
            .get_func(&mut self.store, name)
            .ok_or_else(|| Fail::Other(format!("no function {name}")))?;
        let args = args
            .iter()
            .map(|&a| to_wasmtime(&mut self.store, a))
            .collect::<Result<Vec<_>, _>>()?;
        let n = f.ty(&self.store).results().len();
        let mut out = alloc::vec![wasmtime::Val::I32(0); n];
        let store = &mut self.store;
        let mut ended = None;
        on_stack(self.stack.bytes(), || {
            ended = Some(f.call(&mut *store, &args, &mut out))
        });
        ended.unwrap().map_err(fail)?;
        Ok(out
            .iter()
            .map(|v| from_wasmtime(&mut self.store, v))
            .collect())
    }

    fn get(&mut self, i: usize, name: &str) -> Result<Val, Fail> {
        let instance = self.instance(i)?;
        let g = instance
            .get_global(&mut self.store, name)
            .ok_or_else(|| Fail::Other(format!("no global {name}")))?;
        let v = g.get(&mut self.store);
        Ok(from_wasmtime(&mut self.store, &v))
    }
}
