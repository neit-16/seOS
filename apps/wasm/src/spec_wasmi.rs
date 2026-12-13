//! the specification tests' engine side for `/bin/wasm` (wasmi, `spec.rs`).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use wasmi::{
    ExternRef, F32, F64, Func, Global, Instance, Linker, Memory, MemoryType, Module, Mutability,
    Nullable, Ref, RefType, Store, StoreLimits, StoreLimitsBuilder, Table, TableType, TrapCode,
    V128,
};

use crate::spec::{self, Fail, Val};

pub(crate) struct Wasmi {
    engine: wasmi::Engine,
    store: Store<StoreLimits>,
    linker: Linker<StoreLimits>,
    modules: BTreeMap<usize, Module>,
    instances: BTreeMap<usize, Instance>,
}

impl Wasmi {
    /// `/bin/wasm`'s engine and limits (a module's default memory, `sandbox`), and the
    /// `spectest` module the tests import.
    pub(crate) fn new() -> Result<Wasmi, String> {
        let engine = crate::engine();
        let limits = StoreLimitsBuilder::new()
            .memory_size(spec::MEMORY_MIB << 20)
            .table_elements(1 << 20)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|s| s);
        store.set_fuel(u64::MAX).map_err(|e| e.to_string())?;
        let mut linker = Linker::new(&engine);
        linker.allow_shadowing(true);
        let e = |e: wasmi::errors::LinkerError| e.to_string();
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
        for (n, v) in [
            ("global_i32", wasmi::Val::I32(666)),
            ("global_i64", wasmi::Val::I64(666)),
            ("global_f32", wasmi::Val::F32(F32::from(666.6f32))),
            ("global_f64", wasmi::Val::F64(F64::from(666.6f64))),
        ] {
            let g = Global::new(&mut store, v, Mutability::Const);
            linker.define("spectest", n, g).map_err(e)?;
        }
        let table = Table::new(
            &mut store,
            TableType::new(RefType::Func, 10, Some(20)),
            Ref::Func(Nullable::Null),
        )
        .map_err(|e| e.to_string())?;
        linker.define("spectest", "table", table).map_err(e)?;
        let table64 = Table::new(
            &mut store,
            TableType::new64(RefType::Func, 10, Some(20)),
            Ref::Func(Nullable::Null),
        )
        .map_err(|e| e.to_string())?;
        linker.define("spectest", "table64", table64).map_err(e)?;
        let memory =
            Memory::new(&mut store, MemoryType::new(1, Some(2))).map_err(|e| e.to_string())?;
        linker.define("spectest", "memory", memory).map_err(e)?;
        Ok(Wasmi {
            engine,
            store,
            linker,
            modules: BTreeMap::new(),
            instances: BTreeMap::new(),
        })
    }

    fn wasmi_val(&mut self, v: Val) -> Result<wasmi::Val, Fail> {
        Ok(match v {
            Val::I32(x) => wasmi::Val::I32(x as i32),
            Val::I64(x) => wasmi::Val::I64(x as i64),
            Val::F32(x) => wasmi::Val::F32(F32::from_bits(x)),
            Val::F64(x) => wasmi::Val::F64(F64::from_bits(x)),
            Val::V128(x) => wasmi::Val::V128(V128::from(x)),
            Val::NullFunc => wasmi::Val::FuncRef(Nullable::Null),
            Val::NullExtern => wasmi::Val::ExternRef(Nullable::Null),
            Val::Extern(n) => {
                wasmi::Val::ExternRef(Nullable::Val(ExternRef::new(&mut self.store, n)))
            }
            _ => return Err(Fail::NoType(format!("{v:?}"))),
        })
    }

    fn val_of(&self, v: &wasmi::Val) -> Val {
        match v {
            wasmi::Val::I32(x) => Val::I32(*x as u32),
            wasmi::Val::I64(x) => Val::I64(*x as u64),
            wasmi::Val::F32(x) => Val::F32(x.to_bits()),
            wasmi::Val::F64(x) => Val::F64(x.to_bits()),
            wasmi::Val::V128(x) => Val::V128(x.as_u128()),
            wasmi::Val::FuncRef(Nullable::Null) => Val::NullFunc,
            wasmi::Val::FuncRef(_) => Val::Func,
            wasmi::Val::ExternRef(Nullable::Null) => Val::NullExtern,
            wasmi::Val::ExternRef(Nullable::Val(r)) => r
                .data(&self.store)
                .downcast_ref::<u32>()
                .map_or(Val::Other, |&n| Val::Extern(n)),
        }
    }

    fn instance(&self, i: usize) -> Result<Instance, Fail> {
        self.instances
            .get(&i)
            .copied()
            .ok_or_else(|| Fail::Other(format!("no instance {i}")))
    }
}

fn fail(e: wasmi::Error) -> Fail {
    match e.as_trap_code() {
        Some(TrapCode::StackOverflow) => Fail::Exhausted,
        Some(t) => Fail::Trap(t.to_string()),
        None => Fail::Other(e.to_string()),
    }
}

/// A failed instantiation: an import missing or of the wrong type does not link; the rest
/// (a segment out of bounds, a start function's trap) trap. Wasmi reports a segment that
/// does not fit as a table or memory error, not as a trap code.
fn instantiation(e: wasmi::Error) -> Fail {
    use wasmi::errors::{ErrorKind, InstantiationError as I};
    match e.kind() {
        ErrorKind::Linker(_)
        | ErrorKind::Instantiation(
            I::MismatchedNumberOfImports { .. }
            | I::ImportTypeMismatch { .. }
            | I::GlobalTypeMismatch { .. }
            | I::FuncTypeMismatch { .. }
            | I::TableTypeMismatch { .. }
            | I::MemoryTypeMismatch { .. },
        ) => Fail::Link(e.to_string()),
        _ => match fail(e) {
            Fail::Other(m) => Fail::Trap(m),
            f => f,
        },
    }
}

impl spec::Engine for Wasmi {
    /// `engine()`'s: wasmi's defaults, with its `simd` and `memory64` features, custom page
    /// sizes and wide arithmetic.
    const SUPPORTS: &'static [&'static str] = &[
        "mutable-global",
        "saturating-float-to-int",
        "sign-extension",
        "multi-value",
        "bulk-memory",
        "reference-types",
        "gc-types",
        "simd",
        "relaxed-simd",
        "tail-call",
        "extended-const",
        "multi-memory",
        "memory64",
        "custom-page-sizes",
        "wide-arithmetic",
    ];
    const ON_HOST: bool = false;

    fn load(&mut self, m: usize, bytes: &[u8]) -> Result<(), String> {
        let module = Module::new(&self.engine, bytes).map_err(|e| e.to_string())?;
        self.modules.insert(m, module);
        Ok(())
    }

    fn instantiate(&mut self, i: usize, m: usize) -> Result<(), Fail> {
        let module = self
            .modules
            .get(&m)
            .ok_or_else(|| Fail::Other(format!("module {m} not loaded")))?;
        let instance = self
            .linker
            .instantiate_and_start(&mut self.store, module)
            .map_err(instantiation)?;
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
        let f: Func = instance
            .get_func(&self.store, name)
            .ok_or_else(|| Fail::Other(format!("no function {name}")))?;
        let args = args
            .iter()
            .map(|&a| self.wasmi_val(a))
            .collect::<Result<Vec<_>, _>>()?;
        let ty = f.ty(&self.store);
        let mut out: Vec<wasmi::Val> = ty
            .results()
            .iter()
            .map(|&t| wasmi::Val::default_for_ty(t))
            .collect();
        f.call(&mut self.store, &args, &mut out).map_err(fail)?;
        Ok(out.iter().map(|v| self.val_of(v)).collect())
    }

    fn get(&mut self, i: usize, name: &str) -> Result<Val, Fail> {
        let instance = self.instance(i)?;
        let g = instance
            .get_global(&self.store, name)
            .ok_or_else(|| Fail::Other(format!("no global {name}")))?;
        Ok(self.val_of(&g.get(&self.store)))
    }
}
