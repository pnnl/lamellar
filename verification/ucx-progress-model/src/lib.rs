//! A Stateright model of the progress protocol of Lamellar's UCX lamellae at start-up and teardown (UCX-OOB1/F1 and
//! UCX-TEARDOWN2).
//!
//! The model is a plain [`stateright::Model`]: one global state holding each PE's program counter, its PMI barrier
//! count, whether its runtime worker threads still progress UCX, the flag words it has received, and the one-sided
//! operations in flight. Every PE runs the same fixed program (the PE-0 side of the UCC OOB allgather differs), made of
//! the steps the code takes from `UcxWorld::new` to the end of `UcxWorld::final_teardown`. An action is one step of one
//! PE's main thread, or one progress step of a PE (serving one operation that targets it), or, on hardware RMA, the
//! network completing one operation.
//!
//! The question is only "can the PEs get stuck waiting for each other": data, addresses, UCC itself and UCX internals
//! are not modelled. Code references (`// code:`) are to `lamellar-runtime/src` on `runtime/ucx-hard-0.9`
//! with the UCX-TEARDOWN2 fix; `f2107df0` (base of the fix) and `ff92137c^` (before F1) differ only where noted. See
//! `verification/README.md` section 9 for scope, abstractions and results.

use stateright::{Model, Property};
use std::fmt::Write as _;

/// Most PEs a state can hold (flag words are `u8` bit masks over PEs).
pub const MAXP: usize = 8;
/// Most flag tags (distinct flag-word sets) a program may use.
pub const MAXTAGS: usize = 12;
/// UCC OOB allgather root (team index 0 = world PE 0).
// code: lamellae/ucc.rs oob_collective (~1104): `if my_team_idx == 0`
pub const ROOT: u8 = 0;
/// "No flag": a put whose arrival nobody polls (OOB data puts, endpoint close).
pub const NO_TAG: u8 = u8::MAX;

/// Switches for the fixes. `true` = the fixed behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fixes {
    /// UCX-OOB1/F1 (`ff92137c`): the UCC OOB spin loops call `progress()`. Off: they call `wait_rma()`, a flush, which
    /// progresses only while this PE has its own operations outstanding (`ucp_worker_flush_nbx` returns NULL, and
    /// `Worker::wait_all` returned without progress, when nothing is outstanding).
    // code: ucc.rs ~1109-1112 and ~1180-1183 (F1); before F1 `alloc.wait_rma(); yield_now()`; fabric/worker.rs ~136-145
    pub f1_oob_progress: bool,
    /// UCX-TEARDOWN2 fix: `UcxWorld::barrier` and `UcxWorld::pmi_barrier` run through
    /// `progress_through_barrier`. Off (`f2107df0`): a bare `self.pmi.barrier(false)` that progresses nothing.
    // code: lamellae/ucx_lamellae/fabric.rs barrier ~1161, pmi_barrier ~1167, progress_through_barrier ~564
    pub teardown2_barrier_progress: bool,
    /// UCX-TEARDOWN2 follow-up: `drop_barrier`'s spin calls `lamellae.comm().flush_all()`. Off: atomic
    /// loads only.
    // code: lamellar_team.rs drop_barrier ~1586-1592
    pub drop_barrier_progress: bool,
}

impl Fixes {
    /// The TEARDOWN2 fix: both fixes.
    pub const FIXED: Fixes = Fixes {
        f1_oob_progress: true,
        teardown2_barrier_progress: true,
        drop_barrier_progress: false,
    };
    /// The TEARDOWN2 fix plus the follow-up (progressing `drop_barrier`).
    pub const FIXED2: Fixes = Fixes {
        f1_oob_progress: true,
        teardown2_barrier_progress: true,
        drop_barrier_progress: true,
    };
    /// `f2107df0`: F1 in, world barriers bare.
    pub const BASE_TEARDOWN2: Fixes = Fixes {
        f1_oob_progress: true,
        teardown2_barrier_progress: false,
        drop_barrier_progress: false,
    };
    /// Before `ff92137c`: neither (the teardown is otherwise modelled as at `f2107df0`, see the README).
    pub const BASE_F1: Fixes = Fixes {
        f1_oob_progress: false,
        teardown2_barrier_progress: false,
        drop_barrier_progress: false,
    };
}

/// Model parameters.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Config {
    pub name: &'static str,
    pub n: usize,
    pub fixes: Fixes,
    /// `true`: RMA and atomics are AM-emulated (UD lanes, `rma_am(ud_mlx5)`): an operation is delivered only by a
    /// progress step of its target, which may complete it in the same progress call or leave the completion (the UCP
    /// software-RMA reply, the answer to UD's ack request) to a later one. `false`: hardware RMA (RC, DC): the network
    /// completes an operation with no progress on either side.
    pub emulated: bool,
    /// `true`: from the end of the world build until `lamellae.shutdown()`/`scheduler.shutdown()` in
    /// `LamellarTeamRT::destroy`, the runtime's worker threads keep progressing UCX (the command queue's receive task
    /// calls `background_flush`, idle workers call the progress hook), whatever the main thread is doing.
    // code: lamellae/command_queues.rs recv_data ~992-1033 (loop while `active == Active`, `background_flush`);
    // scheduler/work_stealing.rs ~240-256 (progress hook on a steal miss); lamellar_team.rs destroy ~1257-1259
    pub bg_progress: bool,
    /// `true`: the worker threads stop progressing at `scheduler.begin_shutdown()` (just before `put_dropped`)
    /// instead of at the end of `destroy`. A hypothetical stricter case, to show what `drop_barrier` itself provides.
    // code: lamellar_team.rs destroy ~1253
    pub bg_stops_at_begin_shutdown: bool,
    /// UCC OOB allgathers in the world build (1: `UccContext::new`; 2: also `UccTeam::new`).
    pub oob_rounds: u8,
    /// Lamellar world barriers in the user program, before the world is dropped.
    pub user_barriers: u8,
}

impl Config {
    pub fn new(name: &'static str, n: usize, fixes: Fixes) -> Config {
        assert!((2..=MAXP).contains(&n));
        Config {
            name,
            n,
            fixes,
            emulated: true,
            bg_progress: true,
            bg_stops_at_begin_shutdown: false,
            oob_rounds: 2,
            user_barriers: 1,
        }
    }
}

/// How a spin-wait on a flag word treats progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaitKind {
    /// Calls UCX progress on every iteration (F1's OOB loops, the Lamellar barrier's `flush_all`).
    Progress,
    /// Calls `wait_rma()` (a flush) on every iteration: progresses only while this PE has operations outstanding
    /// (the OOB loops before F1).
    FlushSpin,
    /// Only atomic loads of the flag (`drop_barrier`): the main thread progresses nothing.
    NoProgress,
}

/// One step of a PE's program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// Issue a put (or an endpoint close) to every PE in `to` without waiting; `tag` is the flag word it sets at the
    /// target (`NO_TAG`: none). A put to this PE itself (put_dropped) lands at once (`self` transport).
    Put { tag: u8, to: u8, close: bool },
    /// Issue a get from `from`; the blocking wait is the `Flush` step that follows it.
    Get { from: u8 },
    /// `Worker::wait_all` / `UcxAlloc::wait_rma`, or a blocking get's wait: progress while this PE has operations
    /// outstanding; return when it has none.
    Flush,
    /// Spin until flag word `tag` has a bit for every PE in `from`.
    Wait { tag: u8, from: u8, kind: WaitKind },
    /// A PMI barrier (`PMI2_KVS_Fence`): leaves once every PE has entered the same barrier instance. `progress`:
    /// through `progress_through_barrier` (the fence on a helper thread while this one progresses every worker).
    Pmi { progress: bool },
    /// The runtime's worker threads start (`true`) or are shut down (`false`).
    Bg(bool),
    /// The process has left `UcxWorld::final_teardown` (exit).
    Done,
}

/// A step plus where it is in the code (for traces).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Instr {
    pub step: Step,
    pub what: &'static str,
}

/// An operation in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Op {
    pub from: u8,
    pub to: u8,
    pub kind: OpKind,
    pub tag: u8,
    /// Emulated put/close: the target's AM handler has run (the flag is visible), but the completion that the
    /// initiator's flush waits for is still to be sent by a later progress call of the target. Gets are served in one
    /// step.
    pub delivered: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OpKind {
    Put,
    Get,
    Close,
}

/// One PE.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pe {
    /// Index into the program.
    pub pc: u8,
    /// Inside a `Pmi` step: has entered the barrier.
    pub in_pmi: bool,
    /// PMI barriers entered so far.
    pub pmi: u8,
    /// Worker threads running (background progress).
    pub bg: bool,
    /// Flag words: bit q of `recv[t]` = PE q's put with tag t has landed here.
    pub recv: [u8; MAXTAGS],
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    pub pes: Vec<Pe>,
    /// Operations in flight, sorted (a multiset).
    pub net: Vec<Op>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// PE p's main thread takes its current step (or enters / leaves a PMI barrier).
    Main(u8),
    /// PE `op.to` progresses UCX and serves `op`: runs the AM handler of an undelivered put (the flag lands) and, if
    /// `inline`, completes it in the same progress call; or sends the deferred completion of a delivered one; or
    /// serves a get.
    Progress { op: Op, inline: bool },
    /// Hardware RMA: the network completes `op`.
    Net(Op),
}

#[derive(Clone, Debug)]
pub struct UcxModel {
    pub cfg: Config,
    /// One program per PE (PE 0 differs in the OOB allgather).
    pub progs: Vec<Vec<Instr>>,
    pub ntags: u8,
    /// Per PE: index of the step that starts the worker threads (the end of the world build).
    pub build_end: Vec<usize>,
}

struct Builder {
    n: usize,
    fixes: Fixes,
    progs: Vec<Vec<Instr>>,
    tags: u8,
}

impl Builder {
    fn all(&self) -> u8 {
        ((1u16 << self.n) - 1) as u8
    }
    fn peers(&self, p: usize) -> u8 {
        self.all() & !(1 << p)
    }
    fn tag(&mut self) -> u8 {
        let t = self.tags;
        self.tags += 1;
        assert!((self.tags as usize) <= MAXTAGS, "too many flag tags");
        t
    }
    fn push_all(&mut self, step: Step, what: &'static str) {
        for p in 0..self.n {
            self.progs[p].push(Instr { step, what });
        }
    }
    fn push(&mut self, p: usize, step: Step, what: &'static str) {
        self.progs[p].push(Instr { step, what });
    }

    /// `UcxWorld::barrier` / `pmi_barrier`.
    // code: fabric.rs barrier ~1161, pmi_barrier ~1167 (f2107df0 ~1156/~1160: bare `self.pmi.barrier(false)`)
    fn world_barrier(&mut self, what: &'static str) {
        let progress = self.fixes.teardown2_barrier_progress;
        self.push_all(Step::Pmi { progress }, what);
    }

    /// The Lamellar team barrier, abstracted to one all-to-all round (the code is a dissemination barrier).
    // code: barrier.rs barrier_internal ~242-418: put_unmanaged of barrier_id (~362), `wait_rma` (~379), spin on
    // `atomic_load_usize` with `flush_all()` (~399-414)
    fn lamellar_barrier(&mut self, what: &'static str) {
        let t = self.tag();
        for p in 0..self.n {
            let to = self.peers(p);
            self.push(
                p,
                Step::Put {
                    tag: t,
                    to,
                    close: false,
                },
                what,
            );
            self.push(p, Step::Flush, what);
            self.push(
                p,
                Step::Wait {
                    tag: t,
                    from: to,
                    kind: WaitKind::Progress,
                },
                what,
            );
        }
    }

    /// One UCC OOB allgather (`oob_collective`), the root-serial algorithm.
    // code: ucc.rs oob_collective ~1086-1197
    fn oob(&mut self, what: &'static str) {
        let up = self.tag();
        let down = self.tag();
        let kind = if self.fixes.f1_oob_progress {
            WaitKind::Progress
        } else {
            WaitKind::FlushSpin
        };
        let r = ROOT as usize;
        let nonroot = self.peers(r);
        // root: wait for every PE's flag (~1105-1114), blocking get of each PE's data (~1123-1131), data puts (~1134-1145)
        // and flush (~1151), flag puts (~1153-1159) and flush (~1163)
        self.push(
            r,
            Step::Wait {
                tag: up,
                from: nonroot,
                kind,
            },
            what,
        );
        for q in 0..self.n as u8 {
            if q != ROOT {
                self.push(r, Step::Get { from: q }, what);
                self.push(r, Step::Flush, what);
            }
        }
        self.push(
            r,
            Step::Put {
                tag: NO_TAG,
                to: nonroot,
                close: false,
            },
            what,
        );
        self.push(r, Step::Flush, what);
        self.push(
            r,
            Step::Put {
                tag: down,
                to: nonroot,
                close: false,
            },
            what,
        );
        self.push(r, Step::Flush, what);
        // others: flag put to root (~1174), spin on root's flag (~1180-1183), then (F1 only) `wait_rma` (~1185)
        for p in 0..self.n {
            if p != r {
                self.push(
                    p,
                    Step::Put {
                        tag: up,
                        to: 1 << r,
                        close: false,
                    },
                    what,
                );
                self.push(
                    p,
                    Step::Wait {
                        tag: down,
                        from: 1 << r,
                        kind,
                    },
                    what,
                );
                if self.fixes.f1_oob_progress {
                    self.push(p, Step::Flush, what);
                }
            }
        }
    }
}

impl UcxModel {
    pub fn new(cfg: Config) -> UcxModel {
        let n = cfg.n;
        let mut b = Builder {
            n,
            fixes: cfg.fixes,
            progs: vec![vec![]; n],
            tags: 0,
        };
        // ---- world build: UcxWorld::new (fabric.rs ~292-500), UcxComm::new (comm.rs ~34)
        for p in 0..n {
            let to = b.peers(p);
            // code: fabric.rs ~392-393 warmup_peer_puts / warmup_peer_atomics (puts to every peer, warmup_flush_all)
            b.push(
                p,
                Step::Put {
                    tag: NO_TAG,
                    to,
                    close: false,
                },
                "UcxWorld::new warm-up puts",
            );
            b.push(p, Step::Flush, "UcxWorld::new warmup_flush_all");
        }
        // code: fabric.rs ~408
        b.push_all(
            Step::Pmi { progress: true },
            "UcxWorld::new progress_through_barrier after warm-up",
        );
        // code: fabric.rs ~460-461, a bare PMI barrier in every version (nothing is in flight here)
        b.push_all(
            Step::Pmi { progress: false },
            "UcxWorld::new PMI barrier after initial allocations",
        );
        b.world_barrier("UcxWorld::new world.barrier (~475)");
        if cfg.oob_rounds > 0 {
            b.oob("UccContext::new OOB allgather (~478)");
        }
        b.world_barrier("UcxWorld::new world.barrier (~479)");
        b.world_barrier("UcxWorld::new world.barrier (~482)");
        if cfg.oob_rounds > 1 {
            b.oob("UccTeam::new OOB allgather (~484)");
        }
        // code: comm.rs ~41
        b.world_barrier("UcxComm::new ucx.barrier");
        // the scheduler and the command queue start (LamellarWorldBuilder::build)
        b.push_all(
            Step::Bg(cfg.bg_progress),
            "world build: worker threads start",
        );
        // ---- user program
        for _ in 0..cfg.user_barriers {
            b.lamellar_barrier("user world.barrier()");
        }
        // ---- LamellarWorld::drop (lamellar_world.rs ~649-698)
        b.lamellar_barrier("LamellarWorld::drop team.barrier (~672)");
        b.push_all(Step::Flush, "LamellarWorld::drop team.wait_all (~673)");
        b.lamellar_barrier("LamellarWorld::drop team.barrier (~674)");
        // LamellarTeamRT::destroy (lamellar_team.rs ~1220-1262)
        b.push_all(Step::Flush, "destroy: wait_all (~1243)");
        b.push_all(Step::Flush, "destroy: quiesce (~1247)");
        b.world_barrier("destroy: lamellae.comm().barrier() (~1248)");
        let dropped = b.tag();
        let all = b.all();
        if cfg.bg_stops_at_begin_shutdown {
            b.push_all(
                Step::Bg(false),
                "destroy: scheduler.begin_shutdown (~1253), workers stop progressing",
            );
        }
        // code: lamellar_team.rs put_dropped ~1536-1579: put_unmanaged to every PE (self included), then wait_all
        b.push_all(
            Step::Put {
                tag: dropped,
                to: all,
                close: false,
            },
            "destroy: put_dropped puts (~1254)",
        );
        b.push_all(Step::Flush, "destroy: put_dropped wait_all (~1577)");
        // code: drop_barrier ~1582-1606: atomic loads only; with the follow-up also flush_all() in the spin
        let kind = if cfg.fixes.drop_barrier_progress {
            WaitKind::Progress
        } else {
            WaitKind::NoProgress
        };
        b.push_all(
            Step::Wait {
                tag: dropped,
                from: all,
                kind,
            },
            "destroy: drop_barrier (~1255)",
        );
        b.push_all(
            Step::Bg(false),
            "destroy: lamellae.shutdown + scheduler.shutdown (~1257-1259)",
        );
        b.world_barrier("LamellarWorld::drop lamellae.comm().barrier() (lamellar_world.rs ~690)");
        // UcxComm::drop (comm.rs ~129-176)
        b.world_barrier("UcxComm::drop ucx.barrier (comm.rs ~155)");
        // UcxWorld::final_teardown (fabric.rs ~1331-1390); the xpmem barrier (~1360) is not modelled
        b.world_barrier("final_teardown pmi_barrier (~1338)");
        b.world_barrier("final_teardown pmi_barrier (~1371)");
        // close_endpoints (fabric.rs ~1396-1446, F8): start every close, progress until all are done, then a
        // progressing barrier
        for p in 0..n {
            let to = b.peers(p);
            b.push(
                p,
                Step::Put {
                    tag: NO_TAG,
                    to,
                    close: true,
                },
                "close_endpoints: start_close",
            );
            b.push(
                p,
                Step::Flush,
                "close_endpoints: progress until the closes complete",
            );
        }
        b.push_all(
            Step::Pmi { progress: true },
            "close_endpoints: progress_through_barrier (~1439)",
        );
        b.push_all(Step::Done, "exit");
        let ntags = b.tags;
        let build_end = b
            .progs
            .iter()
            .map(|prog| {
                prog.iter()
                    .position(|i| matches!(i.step, Step::Bg(_)))
                    .expect("Bg step")
            })
            .collect();
        UcxModel {
            cfg,
            progs: b.progs,
            ntags,
            build_end,
        }
    }

    pub fn n(&self) -> usize {
        self.cfg.n
    }

    pub fn instr(&self, s: &State, p: usize) -> Instr {
        self.progs[p][s.pes[p].pc as usize]
    }

    fn outstanding(s: &State, p: u8) -> bool {
        s.net.iter().any(|o| o.from == p)
    }

    fn pmi_released(&self, s: &State, p: usize) -> bool {
        let mine = s.pes[p].pmi;
        s.pes[..self.n()].iter().all(|q| q.pmi >= mine)
    }

    /// Can PE p's main thread take its current step now?
    pub fn can_advance(&self, s: &State, p: usize) -> bool {
        let pe = &s.pes[p];
        match self.instr(s, p).step {
            Step::Put { .. } | Step::Get { .. } | Step::Bg(_) => true,
            Step::Flush => !Self::outstanding(s, p as u8),
            Step::Wait { tag, from, .. } => pe.recv[tag as usize] & from == from,
            Step::Pmi { .. } => !pe.in_pmi || self.pmi_released(s, p),
            Step::Done => false,
        }
    }

    /// Is PE p progressing UCX in this state (its worker threads, or its main thread inside a progressing wait)?
    pub fn progressing(&self, s: &State, p: usize) -> bool {
        let pe = &s.pes[p];
        if pe.bg {
            return true;
        }
        let waiting = !self.can_advance(s, p);
        match self.instr(s, p).step {
            Step::Flush => waiting,
            Step::Wait {
                kind: WaitKind::Progress,
                ..
            } => waiting,
            Step::Wait {
                kind: WaitKind::FlushSpin,
                ..
            } => waiting && Self::outstanding(s, p as u8),
            Step::Wait {
                kind: WaitKind::NoProgress,
                ..
            } => false,
            Step::Pmi { progress } => progress && pe.in_pmi && waiting,
            _ => false,
        }
    }

    /// Nothing left to do: every PE has exited.
    pub fn finished(&self, s: &State) -> bool {
        (0..self.n()).all(|p| self.instr(s, p).step == Step::Done)
    }

    fn insert(net: &mut Vec<Op>, o: Op) {
        let i = net.partition_point(|x| *x <= o);
        net.insert(i, o);
    }

    fn remove(net: &mut Vec<Op>, o: &Op) -> bool {
        match net.iter().position(|x| x == o) {
            Some(i) => {
                net.remove(i);
                true
            }
            None => false,
        }
    }

    fn land(t: &mut State, o: &Op) {
        if o.kind == OpKind::Put && o.tag != NO_TAG {
            t.pes[o.to as usize].recv[o.tag as usize] |= 1 << o.from;
        }
    }

    /// The successor of `s` under `a`, if `a` is enabled.
    pub fn step(&self, s: &State, a: Action) -> Option<State> {
        match a {
            Action::Main(p) => {
                let p = p as usize;
                if !self.can_advance(s, p) {
                    return None;
                }
                let mut t = s.clone();
                match self.instr(s, p).step {
                    Step::Put { tag, to, close } => {
                        for q in 0..self.n() as u8 {
                            if to & (1 << q) == 0 {
                                continue;
                            }
                            let o = Op {
                                from: p as u8,
                                to: q,
                                kind: if close { OpKind::Close } else { OpKind::Put },
                                tag,
                                delivered: false,
                            };
                            if q as usize == p {
                                Self::land(&mut t, &o);
                            } else {
                                Self::insert(&mut t.net, o);
                            }
                        }
                        t.pes[p].pc += 1;
                    }
                    Step::Get { from } => {
                        let o = Op {
                            from: p as u8,
                            to: from,
                            kind: OpKind::Get,
                            tag: NO_TAG,
                            delivered: false,
                        };
                        Self::insert(&mut t.net, o);
                        t.pes[p].pc += 1;
                    }
                    Step::Flush | Step::Wait { .. } => t.pes[p].pc += 1,
                    Step::Bg(on) => {
                        t.pes[p].bg = on;
                        t.pes[p].pc += 1;
                    }
                    Step::Pmi { .. } => {
                        if !t.pes[p].in_pmi {
                            t.pes[p].in_pmi = true;
                            t.pes[p].pmi += 1;
                        } else {
                            t.pes[p].in_pmi = false;
                            t.pes[p].pc += 1;
                        }
                    }
                    Step::Done => return None,
                }
                Some(t)
            }
            Action::Progress { op: o, inline } => {
                if !self.cfg.emulated || !self.progressing(s, o.to as usize) {
                    return None;
                }
                if inline && (o.delivered || o.kind == OpKind::Get) {
                    return None;
                }
                let mut t = s.clone();
                if !Self::remove(&mut t.net, &o) {
                    return None;
                }
                // the AM handler runs: the put lands; unless `inline`, its completion is still to come. Otherwise (a
                // get, or a delivered put's completion) the op is done: removing it is all there is to do.
                if matches!(o.kind, OpKind::Put | OpKind::Close) && !o.delivered {
                    Self::land(&mut t, &o);
                    if !inline {
                        Self::insert(
                            &mut t.net,
                            Op {
                                delivered: true,
                                ..o
                            },
                        );
                    }
                }
                Some(t)
            }
            Action::Net(o) => {
                if self.cfg.emulated {
                    return None;
                }
                let mut t = s.clone();
                if !Self::remove(&mut t.net, &o) {
                    return None;
                }
                Self::land(&mut t, &o);
                Some(t)
            }
        }
    }

    fn candidates(&self, s: &State, out: &mut Vec<Action>) {
        for p in 0..self.n() as u8 {
            out.push(Action::Main(p));
        }
        let mut last: Option<Op> = None;
        for o in &s.net {
            if last != Some(*o) {
                if self.cfg.emulated {
                    out.push(Action::Progress {
                        op: *o,
                        inline: true,
                    });
                    out.push(Action::Progress {
                        op: *o,
                        inline: false,
                    });
                } else {
                    out.push(Action::Net(*o));
                }
                last = Some(*o);
            }
        }
    }

    pub fn has_enabled(&self, s: &State) -> bool {
        let mut c = Vec::new();
        self.candidates(s, &mut c);
        c.into_iter().any(|a| self.step(s, a).is_some())
    }

    // ---------------------------------------------------------------- properties

    /// No deadlock: a state without successors is a finished one.
    pub fn p_no_deadlock(&self, s: &State) -> bool {
        self.finished(s) || self.has_enabled(s)
    }

    /// Is some PE still in the world build (before the worker threads start)?
    pub fn in_build(&self, s: &State) -> bool {
        (0..self.n()).any(|p| (s.pes[p].pc as usize) < self.build_end[p])
    }

    /// The rule the fixes rely on: no PE is stuck in a wait that makes no UCX progress (or has exited) while an
    /// emulated operation targeting it is not yet acknowledged.
    pub fn p_progress_rule(&self, s: &State) -> bool {
        if !self.cfg.emulated {
            return true;
        }
        (0..self.n()).all(|p| {
            let stuck = !self.can_advance(s, p) && !self.progressing(s, p);
            !stuck || !s.net.iter().any(|o| o.to as usize == p)
        })
    }

    fn at(&self, s: &State, p: usize, prefix: &str) -> bool {
        self.instr(s, p).what.starts_with(prefix)
    }

    // ---------------------------------------------------------------- traces

    pub fn pe_summary(&self, s: &State, p: usize) -> String {
        let pe = &s.pes[p];
        let i = self.instr(s, p);
        let mut o = String::new();
        let _ = write!(o, "PE{p}: [{:2}] {} {:?}", pe.pc, i.what, i.step);
        if pe.in_pmi {
            let _ = write!(o, " (in PMI barrier #{})", pe.pmi);
        }
        let _ = write!(o, " bg={}", if pe.bg { "on" } else { "off" });
        let out = s.net.iter().filter(|x| x.from as usize == p).count();
        let inc = s.net.iter().filter(|x| x.to as usize == p).count();
        let _ = write!(o, " out={out} in={inc}");
        if !self.can_advance(s, p) {
            o.push_str(if self.progressing(s, p) {
                " WAIT(progressing)"
            } else {
                " WAIT(no progress)"
            });
        }
        o
    }

    pub fn format_path(&self, init: &State, actions: &[Action]) -> String {
        let mut o = String::new();
        let mut s = init.clone();
        let _ = writeln!(o, "config: {:?}", self.cfg);
        for (i, a) in actions.iter().enumerate() {
            let t = self.step(&s, *a).expect("trace step not enabled");
            let _ = writeln!(o, "{:3}. {:?}", i + 1, a);
            if let Action::Main(p) = a {
                let p = *p as usize;
                if t.pes[p].pc != s.pes[p].pc || t.pes[p].in_pmi != s.pes[p].in_pmi {
                    let _ = writeln!(o, "      {}", self.pe_summary(&t, p));
                }
            }
            s = t;
        }
        let _ = writeln!(o, "final state:");
        for p in 0..self.n() {
            let _ = writeln!(o, "  {}", self.pe_summary(&s, p));
        }
        if !s.net.is_empty() {
            let _ = writeln!(o, "in flight: {:?}", s.net);
        }
        o
    }
}

impl Model for UcxModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        let pe = Pe {
            pc: 0,
            in_pmi: false,
            pmi: 0,
            bg: false,
            recv: [0; MAXTAGS],
        };
        vec![State {
            pes: vec![pe; self.n()],
            net: vec![],
        }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        let mut c = Vec::new();
        self.candidates(s, &mut c);
        actions.extend(c.into_iter().filter(|a| self.step(s, *a).is_some()));
    }

    fn next_state(&self, s: &State, a: Action) -> Option<State> {
        self.step(s, a)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("no deadlock", |m: &Self, s: &State| m.p_no_deadlock(s)),
            // the same, split by phase, so that a start-up deadlock (found first, being shorter) does not hide a
            // teardown one
            Property::always("no deadlock in the world build", |m: &Self, s: &State| {
                !m.in_build(s) || m.p_no_deadlock(s)
            }),
            Property::always(
                "no deadlock after the world build",
                |m: &Self, s: &State| m.in_build(s) || m.p_no_deadlock(s),
            ),
            Property::always(
                "progress rule: no PE blocks without progress while an op to it is unacknowledged",
                |m: &Self, s: &State| m.p_progress_rule(s),
            ),
            // Stateright's `eventually` is checked on terminal states and is bounded (no fairness); with no cycles in
            // this model every path ends, so it says "every maximal path ends with every PE exited".
            Property::eventually("eventually every PE exits", |m: &Self, s: &State| {
                m.finished(s)
            }),
            Property::sometimes("reach: world built", |m: &Self, s: &State| !m.in_build(s)),
            Property::sometimes("reach: every PE exits", |m: &Self, s: &State| m.finished(s)),
            Property::sometimes(
                "reach: a put delivered but not acknowledged",
                |_: &Self, s: &State| s.net.iter().any(|o| o.delivered),
            ),
            Property::sometimes(
                "reach: a PE past drop_barrier while a peer is in put_dropped's flush",
                |m: &Self, s: &State| {
                    let n = m.n();
                    (0..n).any(|p| {
                        m.at(s, p, "destroy: put_dropped wait_all") && !m.can_advance(s, p)
                    }) && (0..n).any(|p| {
                        let pc = s.pes[p].pc as usize;
                        m.progs[p][..pc]
                            .iter()
                            .any(|i| i.what.starts_with("destroy: drop_barrier"))
                    })
                },
            ),
        ]
    }
}

/// The named configurations used by the tests and `run.sh`.
pub mod configs {
    use super::*;

    pub fn by_name(name: &str, n: usize) -> Option<Config> {
        let c = match name {
            "fixed" => Config::new("fixed", n, Fixes::FIXED),
            "fixed-rc" => {
                let mut c = Config::new("fixed-rc", n, Fixes::FIXED);
                c.emulated = false;
                c
            }
            "base-teardown2" => Config::new("base-teardown2", n, Fixes::BASE_TEARDOWN2),
            "base-teardown2-rc" => {
                let mut c = Config::new("base-teardown2-rc", n, Fixes::BASE_TEARDOWN2);
                c.emulated = false;
                c
            }
            "base-f1" => Config::new("base-f1", n, Fixes::BASE_F1),
            "base-f1-rc" => {
                let mut c = Config::new("base-f1-rc", n, Fixes::BASE_F1);
                c.emulated = false;
                c
            }
            // what the fix relies on: drop_barrier's spin progresses nothing, so without the worker threads'
            // background progress the fixed code can still hang there
            "fixed-nobg" => {
                let mut c = Config::new("fixed-nobg", n, Fixes::FIXED);
                c.bg_progress = false;
                c
            }
            "fixed2" => Config::new("fixed2", n, Fixes::FIXED2),
            "fixed2-nobg" => {
                let mut c = Config::new("fixed2-nobg", n, Fixes::FIXED2);
                c.bg_stops_at_begin_shutdown = true;
                c
            }
            _ => return None,
        };
        Some(c)
    }

    pub const NAMES: &[&str] = &[
        "fixed",
        "fixed-rc",
        "base-teardown2",
        "base-teardown2-rc",
        "base-f1",
        "base-f1-rc",
        "fixed-nobg",
        "fixed2",
        "fixed2-nobg",
    ];
}
