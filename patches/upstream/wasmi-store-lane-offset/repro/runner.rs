use wasmi::*;
fn main() {
    let dump: Option<usize> = std::env::var("DUMP").ok().and_then(|v| v.parse().ok());
    for p in std::env::args().skip(1) {
        let b = std::fs::read(&p).unwrap();
        let mut c = Config::default();
        let fuel = std::env::var("FUEL").map_or(true, |v| v != "0");
        c.consume_fuel(fuel);
        let e = Engine::new(&c);
        let m = Module::new(&e, &b[..]).unwrap();
        let mut store = Store::new(&e, StoreLimitsBuilder::new().memory_size(16 << 20).build());
        store.limiter(|s| s);
        if fuel { store.set_fuel(u64::MAX).unwrap(); }
        let mut l = Linker::<StoreLimits>::new(&e);
        l.func_wrap("wasi_snapshot_preview1", "fd_write", |_: Caller<'_, StoreLimits>, _: i32, _: i32, _: i32, _: i32| -> i32 { 0 }).unwrap();
        l.func_wrap("wasi_snapshot_preview1", "proc_exit", |_: Caller<'_, StoreLimits>, c: i32| -> Result<(), Error> { Err(Error::i32_exit(c)) }).unwrap();
        let inst = l.instantiate_and_start(&mut store, &m);
        let r = inst.as_ref().map(|i| i.get_typed_func::<(), ()>(&store, "_start").unwrap().call(&mut store, ()));
        println!("{p}: {r:?}");
        if let (Some(at), Ok(i)) = (dump, &inst) {
            let mem = i.get_memory(&store, "memory").unwrap();
            println!("memory[{at}..+4] = {:02x?}", &mem.data(&store)[at..at + 4]);
        }
    }
}
