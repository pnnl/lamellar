// Pins the `Send`/`Sync` of the public Darc types (and the doc(hidden) pub `DarcInner`) for element types with every
// combination of `Send` and `Sync`, so that tightening the crate-internal types (BE-DARC2) cannot change a public
// auto-trait bound unnoticed. The table below was recorded before that change; any difference fails the test.
//
// Each row is computed at compile time with the inherent-const-over-trait-const trick: `Probe<X>::SEND` resolves to the
// inherent const (true) when `X: Send` holds and to the trait's default (false) otherwise.

use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::MutexGuard;

use super::global_rw_darc::{
    GlobalRwDarcCollectiveWriteGuard, GlobalRwDarcReadGuard, GlobalRwDarcWriteGuard,
};
use super::handle::{
    DarcHandle, GlobalRwDarcCollectiveWriteHandle, GlobalRwDarcHandle, GlobalRwDarcReadHandle,
    GlobalRwDarcWriteHandle, IntoDarcHandle, IntoGlobalRwDarcHandle, IntoLocalRwDarcHandle,
    LocalRwDarcHandle, LocalRwDarcReadHandle, LocalRwDarcWriteHandle,
};
use super::local_rw_darc::{LocalRwDarcReadGuard, LocalRwDarcWriteGuard};
use super::{__NetworkDarc, Darc, DarcInner, GlobalRwDarc, LocalRwDarc, WeakDarc};

struct Probe<T: ?Sized>(PhantomData<T>);
trait NotSend {
    const SEND: bool = false;
}
impl<T: ?Sized> NotSend for Probe<T> {}
impl<T: ?Sized + Send> Probe<T> {
    const SEND: bool = true;
}
trait NotSync {
    const SYNC: bool = false;
}
impl<T: ?Sized> NotSync for Probe<T> {}
impl<T: ?Sized + Sync> Probe<T> {
    const SYNC: bool = true;
}

// element types: Send + Sync, Send only, Sync only, neither
type SendSync = usize;
type SendOnly = Cell<usize>;
type SyncOnly = MutexGuard<'static, usize>;
type Neither = Rc<usize>;

macro_rules! rows {
    ($out:ident, $($ty:ident),* $(,)?) => {$(
        rows!(@one $out, $ty, SendSync);
        rows!(@one $out, $ty, SendOnly);
        rows!(@one $out, $ty, SyncOnly);
        rows!(@one $out, $ty, Neither);
    )*};
    (@one $out:ident, $ty:ident, $elem:ident) => {
        $out.push_str(&format!(
            "{}<{}>: Send={} Sync={}\n",
            stringify!($ty),
            stringify!($elem),
            <Probe<$ty<$elem>>>::SEND,
            <Probe<$ty<$elem>>>::SYNC
        ));
    };
}

fn table() -> String {
    let mut out = String::new();
    rows!(
        out,
        Darc,
        WeakDarc,
        DarcInner,
        LocalRwDarc,
        GlobalRwDarc,
        LocalRwDarcReadGuard,
        LocalRwDarcWriteGuard,
        GlobalRwDarcReadGuard,
        GlobalRwDarcWriteGuard,
        GlobalRwDarcCollectiveWriteGuard,
        LocalRwDarcReadHandle,
        LocalRwDarcWriteHandle,
        GlobalRwDarcReadHandle,
        GlobalRwDarcWriteHandle,
        GlobalRwDarcCollectiveWriteHandle,
        IntoDarcHandle,
        IntoLocalRwDarcHandle,
        IntoGlobalRwDarcHandle,
        DarcHandle,
        LocalRwDarcHandle,
        GlobalRwDarcHandle,
    );
    out.push_str(&format!(
        "__NetworkDarc: Send={} Sync={}\n",
        <Probe<__NetworkDarc>>::SEND,
        <Probe<__NetworkDarc>>::SYNC
    ));
    out
}

const EXPECTED: &str = "\
Darc<SendSync>: Send=true Sync=true\n\
Darc<SendOnly>: Send=false Sync=false\n\
Darc<SyncOnly>: Send=false Sync=false\n\
Darc<Neither>: Send=false Sync=false\n\
WeakDarc<SendSync>: Send=true Sync=true\n\
WeakDarc<SendOnly>: Send=true Sync=false\n\
WeakDarc<SyncOnly>: Send=false Sync=true\n\
WeakDarc<Neither>: Send=false Sync=false\n\
DarcInner<SendSync>: Send=true Sync=true\n\
DarcInner<SendOnly>: Send=true Sync=true\n\
DarcInner<SyncOnly>: Send=true Sync=true\n\
DarcInner<Neither>: Send=true Sync=true\n\
LocalRwDarc<SendSync>: Send=true Sync=true\n\
LocalRwDarc<SendOnly>: Send=true Sync=true\n\
LocalRwDarc<SyncOnly>: Send=false Sync=false\n\
LocalRwDarc<Neither>: Send=false Sync=false\n\
GlobalRwDarc<SendSync>: Send=true Sync=true\n\
GlobalRwDarc<SendOnly>: Send=true Sync=true\n\
GlobalRwDarc<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarc<Neither>: Send=false Sync=false\n\
LocalRwDarcReadGuard<SendSync>: Send=true Sync=true\n\
LocalRwDarcReadGuard<SendOnly>: Send=false Sync=false\n\
LocalRwDarcReadGuard<SyncOnly>: Send=false Sync=false\n\
LocalRwDarcReadGuard<Neither>: Send=false Sync=false\n\
LocalRwDarcWriteGuard<SendSync>: Send=true Sync=true\n\
LocalRwDarcWriteGuard<SendOnly>: Send=false Sync=false\n\
LocalRwDarcWriteGuard<SyncOnly>: Send=false Sync=false\n\
LocalRwDarcWriteGuard<Neither>: Send=false Sync=false\n\
GlobalRwDarcReadGuard<SendSync>: Send=true Sync=true\n\
GlobalRwDarcReadGuard<SendOnly>: Send=true Sync=false\n\
GlobalRwDarcReadGuard<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarcReadGuard<Neither>: Send=false Sync=false\n\
GlobalRwDarcWriteGuard<SendSync>: Send=true Sync=true\n\
GlobalRwDarcWriteGuard<SendOnly>: Send=true Sync=false\n\
GlobalRwDarcWriteGuard<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarcWriteGuard<Neither>: Send=false Sync=false\n\
GlobalRwDarcCollectiveWriteGuard<SendSync>: Send=true Sync=true\n\
GlobalRwDarcCollectiveWriteGuard<SendOnly>: Send=true Sync=false\n\
GlobalRwDarcCollectiveWriteGuard<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarcCollectiveWriteGuard<Neither>: Send=false Sync=false\n\
LocalRwDarcReadHandle<SendSync>: Send=true Sync=false\n\
LocalRwDarcReadHandle<SendOnly>: Send=true Sync=false\n\
LocalRwDarcReadHandle<SyncOnly>: Send=false Sync=false\n\
LocalRwDarcReadHandle<Neither>: Send=false Sync=false\n\
LocalRwDarcWriteHandle<SendSync>: Send=true Sync=false\n\
LocalRwDarcWriteHandle<SendOnly>: Send=true Sync=false\n\
LocalRwDarcWriteHandle<SyncOnly>: Send=false Sync=false\n\
LocalRwDarcWriteHandle<Neither>: Send=false Sync=false\n\
GlobalRwDarcReadHandle<SendSync>: Send=true Sync=true\n\
GlobalRwDarcReadHandle<SendOnly>: Send=true Sync=true\n\
GlobalRwDarcReadHandle<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarcReadHandle<Neither>: Send=false Sync=false\n\
GlobalRwDarcWriteHandle<SendSync>: Send=true Sync=true\n\
GlobalRwDarcWriteHandle<SendOnly>: Send=true Sync=true\n\
GlobalRwDarcWriteHandle<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarcWriteHandle<Neither>: Send=false Sync=false\n\
GlobalRwDarcCollectiveWriteHandle<SendSync>: Send=true Sync=true\n\
GlobalRwDarcCollectiveWriteHandle<SendOnly>: Send=true Sync=true\n\
GlobalRwDarcCollectiveWriteHandle<SyncOnly>: Send=false Sync=false\n\
GlobalRwDarcCollectiveWriteHandle<Neither>: Send=false Sync=false\n\
IntoDarcHandle<SendSync>: Send=true Sync=false\n\
IntoDarcHandle<SendOnly>: Send=false Sync=false\n\
IntoDarcHandle<SyncOnly>: Send=false Sync=false\n\
IntoDarcHandle<Neither>: Send=false Sync=false\n\
IntoLocalRwDarcHandle<SendSync>: Send=true Sync=false\n\
IntoLocalRwDarcHandle<SendOnly>: Send=false Sync=false\n\
IntoLocalRwDarcHandle<SyncOnly>: Send=false Sync=false\n\
IntoLocalRwDarcHandle<Neither>: Send=false Sync=false\n\
IntoGlobalRwDarcHandle<SendSync>: Send=true Sync=false\n\
IntoGlobalRwDarcHandle<SendOnly>: Send=false Sync=false\n\
IntoGlobalRwDarcHandle<SyncOnly>: Send=false Sync=false\n\
IntoGlobalRwDarcHandle<Neither>: Send=false Sync=false\n\
DarcHandle<SendSync>: Send=true Sync=false\n\
DarcHandle<SendOnly>: Send=true Sync=false\n\
DarcHandle<SyncOnly>: Send=true Sync=false\n\
DarcHandle<Neither>: Send=true Sync=false\n\
LocalRwDarcHandle<SendSync>: Send=true Sync=false\n\
LocalRwDarcHandle<SendOnly>: Send=true Sync=false\n\
LocalRwDarcHandle<SyncOnly>: Send=true Sync=false\n\
LocalRwDarcHandle<Neither>: Send=true Sync=false\n\
GlobalRwDarcHandle<SendSync>: Send=true Sync=false\n\
GlobalRwDarcHandle<SendOnly>: Send=true Sync=false\n\
GlobalRwDarcHandle<SyncOnly>: Send=true Sync=false\n\
GlobalRwDarcHandle<Neither>: Send=true Sync=false\n\
__NetworkDarc: Send=true Sync=true\n\
";

#[test]
fn public_darc_auto_traits_unchanged() {
    let got = table();
    if got != EXPECTED {
        println!("{got}");
    }
    assert_eq!(got, EXPECTED);
}

// The crate-internal types tightened by BE-DARC2: `DarcCommPtr<T>` is `Send`/`Sync` only for `T: Send + Sync`, and
// the drop AM, no longer generic, is `Send + Sync` by its fields (it holds `DarcCommPtr<()>`). Checked at compile time.
const _: () = {
    use super::{DarcCommPtr, DroppedWaitAM};
    assert!(<Probe<DarcCommPtr<SendSync>>>::SEND && <Probe<DarcCommPtr<SendSync>>>::SYNC);
    assert!(!<Probe<DarcCommPtr<SendOnly>>>::SEND && !<Probe<DarcCommPtr<SendOnly>>>::SYNC);
    assert!(!<Probe<DarcCommPtr<SyncOnly>>>::SEND && !<Probe<DarcCommPtr<SyncOnly>>>::SYNC);
    assert!(!<Probe<DarcCommPtr<Neither>>>::SEND && !<Probe<DarcCommPtr<Neither>>>::SYNC);
    assert!(<Probe<DarcCommPtr<()>>>::SEND && <Probe<DarcCommPtr<()>>>::SYNC);
    assert!(<Probe<DroppedWaitAM>>::SEND && <Probe<DroppedWaitAM>>::SYNC);
};
