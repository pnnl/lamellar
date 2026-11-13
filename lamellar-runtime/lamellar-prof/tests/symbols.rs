#![cfg(all(feature = "backtrace-prof", not(feature = "use-lamellar")))]

lamellar_prof::init_prof_bt!();

#[test]
fn cleans_legacy_and_v0_symbols() {
    for (raw, expected) in [
        ("_ZN4demo6worker17h0123456789abcdefE", "demo::worker"),
        ("_RNvCs6DXkGYLi8lr_2cc5spawn", "cc::spawn"),
        ("_RNCNCNgCs6DXkGYLi8lr_2cc5spawn00B5_", "cc::spawn"),
        ("_RINvC4demo6workerjE", "demo::worker"),
    ] {
        assert_eq!(
            MyTimer::clean_symbol(backtrace::SymbolName::new(raw.as_bytes())),
            expected
        );
    }
}

#[test]
fn strips_nested_closures_and_turbofish() {
    for suffix in ["::{{closure}}::{{closure}}", "::{closure#0}::{closure#12}"] {
        let symbol = format!("demo::worker::<Vec<u8>>{suffix}");
        assert_eq!(
            MyTimer::strip_generics(MyTimer::strip_closure_suffix(&symbol)),
            "demo::worker"
        );
    }
    assert_eq!(
        MyTimer::strip_generics("demo::Type<u8>::worker::<u16>"),
        "demo::Type::worker"
    );
    assert_eq!(
        MyTimer::strip_closure_suffix("demo::{closure#bad}"),
        "demo::{closure#bad}"
    );
}

#[test]
fn recognizes_runtime_noise_after_demangling() {
    for symbol in [
        "std::thread::spawn",
        "core::ops::function::FnOnce::call_once",
        "demo::worker::{closure#0}",
        "demo::worker::{{closure}}",
    ] {
        assert!(MyTimer::is_noise(symbol), "{symbol}");
    }
    assert!(!MyTimer::is_noise("demo::worker"));
}

#[inline(never)]
#[lamellar_prof::prof]
fn profiled_worker<T>() {
    std::hint::black_box(std::any::type_name::<T>());
}

#[test]
fn resolves_live_profiled_call() {
    profiled_worker::<u64>();
    let timer = _prof_timer();
    let (ips, record) = timer
        .calls
        .iter()
        .find(|(_, record)| record.func_name.starts_with("profiled_worker<"))
        .expect("instrumented function should record a call");
    let path = MyTimer::resolve_path(ips, &record.func_name);
    assert!(
        path.last().unwrap().ends_with("::profiled_worker"),
        "{path:?}"
    );
    assert!(
        path.iter()
            .all(|name| !name.contains('[') && !name.ends_with("::")),
        "{path:?}"
    );
}
