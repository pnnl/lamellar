/*
 * A Promela model of the cross-PE protocols of Lamellar's Darc (VERIFY-DARC1, phase 2: liveness).
 *
 * The same protocols, at the same abstraction, as the Stateright model in ../darc-model/src/lib.rs: the drop
 * consensus (block_on_outstanding_inner with its five-barrier loop, FinishedAm credits, DroppedWaitAM, free),
 * the conversion into_globalrw, the DistRwLock on team rank 0 with its LockAm / UnlockAm, and WeakDarc
 * downgrade / upgrade. Every step below is one action of the Stateright model and carries the same name; the
 * `code:` references are to lamellar-runtime/src at hardening-0.9 36a9c37d (darc.rs, darc/global_rw_darc.rs,
 * darc/handle.rs) and, for the FIFO lock (LOCK_FIFO), to the GLA-SLOW1 fix A commit 0f572e1f.
 *
 * Structure. All state is global. Each PE runs three processes: User (the main program, the strong handles held
 * by received AMs or upgrades, the WeakDarc, the second halves of Darc::drop), Coll (the protocol task: the
 * conversion future or DroppedWaitAM) and Net (the delivery of messages addressed to that PE). Team rank 0 also
 * runs LockExec (the LockAms executing there; not used with LOCK_FIFO). Every option of every process is one
 * d_step that returns to the loop head, so a state is exactly the Stateright state (process counters are
 * constant). Weak fairness (pan -f) is per process: a PE's Net, Coll and User tasks each run eventually if they
 * stay enabled. Busy-wait loops of the code are blocked guards here, as in the Stateright model.
 *
 * Configuration: cpp macros (see run-spin.sh, which maps the Stateright configuration names to them).
 */

/* ------------------------------------------------------------------------------------------- configuration */
#ifndef N
#define N 2
#endif
#ifndef SCEN_CONV          /* 0: drop scenario, 1: convert scenario */
#define SCEN_CONV 0
#endif
#ifndef FIX_H1             /* H-1 generation check */
#define FIX_H1 1
#endif
#ifndef FIX_GRWD           /* GRWD-DROP1: swap before the closing barrier */
#define FIX_GRWD 1
#endif
#ifndef FIX_C1_THR         /* DARC-REVIEW1 C1: exact threshold */
#define FIX_C1_THR 1
#endif
#ifndef FIX_C1_ORDER       /* DARC-REVIEW1 C1: local_cnt raised before the ref count */
#define FIX_C1_ORDER 1
#endif
#ifndef FIX_C4             /* DARC-REVIEW1 C4: warn, no restart */
#define FIX_C4 1
#endif
#ifndef FIX_UPG2           /* DARC-UPG2 guard: upgrade fails once own mode is Dropping/Dropped (0.9.x) */
#define FIX_UPG2 0
#endif
#ifndef LOCK_FIFO          /* GLA-SLOW1 fix A: FIFO waiter queue on rank 0 */
#define LOCK_FIFO 0
#endif
#ifndef SENDS
#define SENDS 1
#endif
#ifndef HOPS               /* 0 or 1 */
#define HOPS 1
#endif
#ifndef SENDERS
#define SENDERS 255
#endif
#ifndef WEAK
#define WEAK 0
#endif
#ifndef WEAK_PES
#define WEAK_PES 255
#endif
#ifndef LOCK
#define LOCK 0
#endif
#ifndef DROP_AFTER
#define DROP_AFTER 0
#endif
#ifndef TIMEOUTS
#define TIMEOUTS 0
#endif
#ifndef VISIBLE_PUTS
#define VISIBLE_PUTS 1
#endif
/* SAFETY_CHECKS: assert the safety properties after every step (the safety run); off in the LTL runs.
 * SEEN: keep Stateright's reachability ghost bits in the state, so that the state counts can be compared. */

#define R0 0
#define NN (N*N)
#define IX(p,q) ((p)*N+(q))

/* modes (darc.rs enum DarcMode ~198) */
#define MD_DARC 0
#define MD_GRW 1
#define MD_DROPPING 2
#define MD_DROPPED 3
#define MD_RESTART 4
#define launched(m) ((m) >= MD_DROPPING)

/* main program */
#define M_START 0
#define M_START_DG 1
#define M_CONVERTING 2
#define M_CONVERTED 3
#define M_LOCKWAIT 4      /* + kind */
#define M_LOCKED 6        /* + kind */
#define M_UNLOCKED 8
#define M_IDLE 9
#define M_DONE 10
#define K_READ 0
#define K_WRITE 1
#define G_NONE 0          /* guard[p] = 1 + kind */

/* protocol task */
#define C_NONE 0
#define C_CONV 1
#define C_DROP 2
#define PC_IDLE 0
#define CVSTART 1
#define BAWAITALL 2
#define BWAITTHR0 3
#define BSENDFIN0 4
#define BWAITORIG 5
#define BBAR0W 6
#define BWAITTHR 7
#define BSENDFIN 8
#define BBAR1W 9
#define BBAR2W 10
#define BBAR3W 11
#define BBAR4W 12
#define BBAR5W 13
#define BBARFW 14
#define BWAITSTATE 15
#define BLASTBARW 16
#define BRWAIT 17
#define CVSWAP 19
#define CVBARW 20
#define DWAITDROPPED 21
#define DINVALIDATE 22
#define DWAITCOUNTS 23
#define PC_DONE 24

#define WNONE 7           /* DistRwLock::writer == num_pes */

/* violations (as V_* in lib.rs) */
#define V_MAF 1
#define V_LOCK_OLD 2
#define V_UNDERFLOW 4
#define V_FWR 8
#define V_UNLOCK_MISMATCH 16
#define V_HEADER 32
#define V_RECV_STALE 64
#define VTERM 247
#define NOTERM ((viol & VTERM) == 0)

/* reachability ghosts (S_* in lib.rs) */
#ifdef SEEN
#define SEE(b) seen = seen | (b)
#else
#define SEE(b) skip
#endif
#define S_RESEND 1
#define S_UPGRADE_OK 2
#define S_UPGRADE_FAIL_GEN 4
#define S_CONSENSUS_REPEAT 8
#define S_LOCK_GRANTED 16
#define S_RESTART 32
#define S_FIN_SENT 64
#define S_RECV_DURING_DROP 128
#define S_UPGRADE_AFTER_CONSENSUS 256

/* ------------------------------------------------------------------------------------------------- state */
/* DarcInner (darc.rs ~310-357) */
byte local_cnt[N];
byte total_local[N];
byte dist_cnt[N];
byte total_dist[N];
byte ref_cnt[NN];         /* [p][q]: references p received from q not yet returned */
byte total_ref[NN];
byte mode[NN];            /* [p][q]: p's view of q's mode */
byte mode_ref[NN];
bit mode_bar[NN];
bit valid[N];
byte generation[N];
byte weak_cnt[N];
byte am_out[N];
byte bar[N];              /* per-Darc barrier arrivals, normalised to min 0 */
/* the DistRwLock on R0 (global_rw_darc.rs ~33-44) */
byte readers;
byte writer = WNONE;
bit lt_on[N];             /* a LockAm from PE f executes (or, LOCK_FIFO, waits) on R0 */
bit lt_kind[N];
bit lt_st[N];
#if LOCK_FIFO
byte fq[N];               /* FIFO waiters (0f572e1f WaitQueue), front at 0 */
byte fql;
#endif
/* tasks */
byte main[N];
bit main_ver[N];
bit has_weak[N];
byte wgen[N];
bit wver[N];
bit wupg[N];
bit wtried[N];
/* holders: received AMs before / after from_network_darc's second increment, and live handles */
#define HPI(p,f,v,h) ((((p)*N+(f))*2+(v))*2+(h))
#define HLI(p,v,h,u) ((((p)*2+(v))*2+(h))*2+(u))
byte hpend[N*N*4];
byte hlive[N*8];
byte tails[N];
byte coll[N];
byte pc[N];
/* block_on_outstanding_inner's variables (~929-1236) */
byte b_target[N];
byte b_thr[N];
bit b_last[N];
byte b_orig[N];
byte b_prev[NN];
byte b_oldref[NN];
byte b_oldlocal[N];
byte b_olddist[N];
bit b_out[N];
bit b_bid[N];
byte b_widx[N];
/* ghosts */
bit item_ver[N];
bit freed[N];
bit hdr_rel[N];
bit conv_started[N];
bit conv_done[N];
byte guardk[N];
/* messages in flight, as counts (delivery order is arbitrary) */
#define AMI(f,t,v,h) ((((f)*N+(t))*2+(v))*2+(h))
#define FMAX 4
#define FI(t,c) ((t)*FMAX+(c)-1)
#define MDI(f,t,m) (((f)*N+(t))*5+(m))
#define LKI(f,k) ((f)*2+(k))
byte n_am[N*N*4];
byte n_fin[N*FMAX];
byte n_mode[N*N*5];
byte n_lock[N*2];
byte n_lockok[N];
byte n_unlock[N*2];
byte n_unlockok[N];
byte sends_left = SENDS;
byte timeouts_left = TIMEOUTS;
byte viol;
#ifdef SEEN
short seen;
#endif
/* derived counters (functions of the state above, so they add no states; they keep the predicates cheap) */
byte nh[N];               /* holders on p (pending + live) */
byte nhv[N*2];            /* holders on p typed for item version v */
byte nupg[N*2];           /* live holders made by upgrade, by version */
byte nam;                 /* Darc AMs in flight */
byte nmsg;                /* messages in flight */

hidden byte hq;
hidden byte hc;
hidden byte hs;
hidden byte hm;
hidden byte hb;
hidden byte hcur;
hidden short reported;    /* safety run: which properties were already reported (outside the state vector) */

/* -------------------------------------------------------------------------------------- iteration helpers */
#if N == 2
#define ANYQ(E,p) (E(p,0) || E(p,1))
#define ALLQ(E,p) (E(p,0) && E(p,1))
#define ALLP(E) (E(0) && E(1))
#define ANYP(E) (E(0) || E(1))
#define FORQ(M,p) M(p,0) M(p,1)
#else
#define ANYQ(E,p) (E(p,0) || E(p,1) || E(p,2))
#define ALLQ(E,p) (E(p,0) && E(p,1) && E(p,2))
#define ALLP(E) (E(0) && E(1) && E(2))
#define ANYP(E) (E(0) || E(1) || E(2))
#define FORQ(M,p) M(p,0) M(p,1) M(p,2)
#endif
#define REFNZ(p,q) (ref_cnt[IX(p,q)] > 0)
#define ISRS(p,q) (mode[IX(p,q)] == MD_RESTART)
#define BARGE(p,q) (bar[q] >= bar[p])
#define can_pass(p) ALLQ(BARGE,p)
#define any_ref(p) ANYQ(REFNZ,p)
#define has_restart(p) ANYQ(ISRS,p)

/* ------------------------------------------------------------------------------------------ state helpers */
inline msg_add() { nmsg++ }
inline msg_del() { nmsg-- }

inline hp_add(p,f,v,h) { hpend[HPI(p,f,v,h)]++; nh[p]++; nhv[(p)*2+(v)]++ }
inline hp_del(p,f,v,h) { hpend[HPI(p,f,v,h)]--; nh[p]--; nhv[(p)*2+(v)]-- }
inline hl_add(p,v,h,u) { hlive[HLI(p,v,h,u)]++; nh[p]++; nhv[(p)*2+(v)]++; if :: u -> nupg[(p)*2+(v)]++ :: else fi }
inline hl_del(p,v,h,u) { hlive[HLI(p,v,h,u)]--; nh[p]--; nhv[(p)*2+(v)]--; if :: u -> nupg[(p)*2+(v)]-- :: else fi }

/* send_finished: swap every ref_cnt[p][q] to zero, FinishedAm for each non-zero one.  code: ~760-816 */
inline send_finished(p) {
  for (hq : 0 .. N-1) {
    hc = ref_cnt[IX(p,hq)];
    if
    :: hc > 0 ->
       assert(hc <= FMAX);
       ref_cnt[IX(p,hq)] = 0;
       n_fin[FI(hq,hc)]++; msg_add();
       SEE(S_FIN_SENT)
    :: else
    fi
  }
}

/* first half of Darc::drop.  code: ~2067-2085 */
inline darc_drop(p) {
  if
  :: local_cnt[p] == 0 -> viol = viol | V_UNDERFLOW
  :: else ->
     hc = local_cnt[p];
     local_cnt[p]--;
     if
     :: hc == 1 && any_ref(p) -> send_finished(p)
     :: else
     fi;
     tails[p]++
  fi
}

/* clone + serialize into an AM.  code: Clone ~1959, DarcSerde::ser ~617, From<Darc> ~2527 */
inline send_darc(p,to,v,h) {
  dist_cnt[p]++; total_dist[p]++; total_local[p]++;
  n_am[AMI(p,to,v,h)]++; nam++; msg_add()
}

/* broadcast_state.  code: ~890-920 */
inline broadcast(p,m) {
  hm = m;
  mode[IX(p,p)] = hm;
  for (hq : 0 .. N-1) {
    if
    :: hq != p ->
#if VISIBLE_PUTS
       if :: freed[hq] -> viol = viol | V_MAF :: else fi;
       mode[IX(hq,p)] = hm
#else
       n_mode[MDI(p,hq,hm)]++; msg_add()
#endif
    :: else
    fi
  }
}

inline arrive(p) { bar[p]++ }

/* barrier counts relative to the slowest PE */
#define BARPOS(p) (bar[p] > 0)
inline normalise() {
  if
  :: ALLP(BARPOS) -> for (hq : 0 .. N-1) { bar[hq]-- }
  :: else
  fi
}

#define THR_DROP (FIX_C1_THR -> 0 : 1)

inline boo_start(p,tg,th,lb) {
  b_orig[p] = mode[IX(p,p)];        /* code: ~943 */
  b_target[p] = tg; b_thr[p] = th; b_last[p] = lb;
  for (hq : 0 .. N-1) { b_prev[IX(p,hq)] = 0; b_oldref[IX(p,hq)] = 0 }
  b_oldlocal[p] = 0; b_olddist[p] = 0; b_out[p] = 1; b_bid[p] = 1; b_widx[p] = 0;
  pc[p] = BAWAITALL
}

/* the RestartDrop path.  code: ~1021-1039, ~1215-1230 */
inline restart(p) {
  SEE(S_RESTART);
  broadcast(p, MD_RESTART);
  b_widx[p] = 0;
  pc[p] = BRWAIT
}

/* loop top: RestartDrop check, zero the barrier words.  code: ~1015-1056 */
inline loop_top(p) {
  if
  :: has_restart(p) -> restart(p)
  :: else ->
     b_out[p] = 0;
     for (hq : 0 .. N-1) { mode_bar[IX(p,hq)] = 0 }
     pc[p] = BWAITTHR
  fi
}

inline boo_done(p) {
  if
  :: coll[p] == C_CONV -> pc[p] = CVSWAP
  :: else -> b_widx[p] = 0; pc[p] = DWAITDROPPED
  fi
}

/* handle.rs ~1058-1060: OrigDarc dropped, the main program holds the GlobalRwDarc */
inline conv_return(p) {
  local_cnt[p]--;
  main[p] = M_CONVERTED;
  main_ver[p] = item_ver[p];
  conv_done[p] = 1;
  coll[p] = C_NONE;
  pc[p] = PC_IDLE
}

#define HOLDS_MAIN(p) (main[p] != M_DONE)
#define REFS_ON(p) (nh[p] > 0 || HOLDS_MAIN(p) || wupg[p])
#define refs_exist (ANYP(REFS_ON) || nam > 0)

/* ---------------------------------------------------------------------------------------- safety checks */
#define HDR_OK(p) (!hdr_rel[p] || !has_weak[p])
#define WEAK_OK(p) (nupg[(p)*2 + 1 - item_ver[p]] == 0)
#define MAINV_OK(p) (!(main[p] >= M_CONVERTED && main[p] <= M_IDLE) || main_ver[p] == item_ver[p])
#define STALE_OK(p) (nhv[(p)*2 + 1 - item_ver[p]] == 0 && MAINV_OK(p))
#define GW(p) (guardk[p] == 1 + K_WRITE)
#define GR(p) (guardk[p] == 1 + K_READ)
#if N == 2
#define NW (GW(0) + GW(1))
#define NR (GR(0) + GR(1))
#else
#define NW (GW(0) + GW(1) + GW(2))
#define NR (GR(0) + GR(1) + GR(2))
#endif
#define MOK(p,q) (mode[IX(p,q)] == MD_GRW || mode[IX(p,q)] == MD_DROPPING || mode[IX(p,q)] == MD_DROPPED)
#define MODES_OK(p) ALLQ(MOK,p)
#define CONVD(p) (conv_done[p])

#define P_NO_MSG_AFTER_FREE ((viol & V_MAF) == 0)
#define P_FREE_WITHOUT_REFS ((viol & V_FWR) == 0)
#define P_HEADER_AFTER_WEAKS ((viol & V_HEADER) == 0 && ALLP(HDR_OK))
#define P_LOCK_SEES_LOCK ((viol & V_LOCK_OLD) == 0)
#define P_WEAK_NOT_STALE (ALLP(WEAK_OK))
#define P_NO_STALE_HANDLE ((viol & V_RECV_STALE) == 0 && ALLP(STALE_OK))
#define P_LOCK_MUTEX ((viol & V_UNLOCK_MISMATCH) == 0 && (NW == 0 || (NW == 1 && NR == 0)))
#define P_MODES_AGREE (!ANYP(CONVD) || ALLP(MODES_OK))
#define P_NO_UNDERFLOW ((viol & V_UNDERFLOW) == 0)

/* finished: every task done, nothing in flight (lib.rs finished()) */
#define FIN_PE(p) ((main[p] == M_DONE || main[p] == M_IDLE) && nh[p] == 0 && tails[p] == 0 && !lt_on[p] \
                   && (pc[p] == PC_IDLE || pc[p] == PC_DONE) && !wupg[p])
#define FINISHED (nmsg == 0 && ALLP(FIN_PE))

#ifdef SAFETY_CHECKS
#define REPORT(bit, cond) if :: !(reported & (bit)) && !(cond) -> reported = reported | (bit); assert(cond) :: else fi
inline check() {
  REPORT(1, P_NO_MSG_AFTER_FREE);
  REPORT(2, P_FREE_WITHOUT_REFS);
  REPORT(4, P_HEADER_AFTER_WEAKS);
  REPORT(8, P_LOCK_SEES_LOCK);
  REPORT(16, P_WEAK_NOT_STALE);
  REPORT(32, P_NO_STALE_HANDLE);
  REPORT(64, P_LOCK_MUTEX);
  REPORT(128, P_MODES_AGREE);
  REPORT(256, P_NO_UNDERFLOW)
}
#else
inline check() { skip }
#endif

/* ---------------------------------------------------------------------------------------- the DistRwLock */
#if LOCK_FIFO
/* 0f572e1f: can_grant / take / grant_waiting. A grant sends the LockAm's return at once (the woken AM's poll and
 * its return are one step; the requester only sees the return). */
#define CAN_GRANT(k) (writer == WNONE && ((k) == K_READ || readers == 0))
inline take_grant(f) {
  if :: lt_kind[f] == K_READ -> readers++ :: else -> writer = f fi;
  lt_on[f] = 0; lt_kind[f] = 0; lt_st[f] = 0;
  n_lockok[f]++; msg_add()
}
inline grant_waiting() {
  do
  :: fql > 0 && CAN_GRANT(lt_kind[fq[0]]) ->
     hs = fq[0];
     for (hq : 1 .. N-1) { fq[hq-1] = fq[hq] }
     fq[N-1] = 0; fql--;
     take_grant(hs)
  :: else -> break
  od
}
#endif

/* ------------------------------------------------------------------------------------------- User(p) */
/* MainSend(p,to).  code: spawn_am_pe(to, Am{d: d.clone()}) */
#define MSEND(p,to) :: d_step { NOTERM && (main[p] == M_START || main[p] == M_START_DG) && sends_left > 0 \
     && (to) != p && ((SENDERS >> p) & 1) -> sends_left--; send_darc(p,to,main_ver[p],HOPS); normalise(); check() }

/* HolderRecv(p): from_network_darc's second increment.  code: ~2624-2625 */
#define HRECV(p,f,v,h) :: d_step { NOTERM && hpend[HPI(p,f,v,h)] > 0 -> \
     if :: FIX_C1_ORDER -> ref_cnt[IX(p,f)]++; total_ref[IX(p,f)]++ \
        :: else -> local_cnt[p]++; total_local[p]++ fi; \
     hp_del(p,f,v,h); hl_add(p,v,h,0); normalise(); check() }
#define HRECV_F(p,f) HRECV(p,f,0,0) HRECV(p,f,0,1) HRECV(p,f,1,0) HRECV(p,f,1,1)

/* HolderSend(p,to): a received Darc re-sent */
#define HSEND(p,v,u,to) :: d_step { NOTERM && hlive[HLI(p,v,1,u)] > 0 && (to) != p -> \
     hl_del(p,v,1,u); hl_add(p,v,0,u); SEE(S_RESEND); send_darc(p,to,v,0); normalise(); check() }
#define HSEND_T(p,to) HSEND(p,0,0,to) HSEND(p,0,1,to) HSEND(p,1,0,to) HSEND(p,1,1,to)

/* HolderDrop(p) */
#define HDROP(p,v,h,u) :: d_step { NOTERM && hlive[HLI(p,v,h,u)] > 0 -> hl_del(p,v,h,u); darc_drop(p); normalise(); check() }

proctype User(byte p) {
end_user:
  do
  FORQ(MSEND, p)
  /* MainDowngrade.  code: ~1460-1478 */
  :: d_step { NOTERM && main[p] == M_START && WEAK && ((WEAK_PES >> p) & 1) ->
       has_weak[p] = 1; wgen[p] = generation[p]; wver[p] = main_ver[p]; wupg[p] = 0; wtried[p] = 0;
       weak_cnt[p]++; main[p] = M_START_DG; normalise(); check() }
  /* MainDrop.  code: ~2067 */
  :: d_step { NOTERM && (((main[p] == M_START || main[p] == M_START_DG) && !SCEN_CONV)
               || ((main[p] == M_UNLOCKED || main[p] == M_CONVERTED) && DROP_AFTER
                   && (main[p] == M_UNLOCKED || !LOCK))) ->
       main[p] = M_DONE; darc_drop(p); normalise(); check() }
  /* MainIdle */
  :: d_step { NOTERM && ((main[p] == M_UNLOCKED && !DROP_AFTER)
               || (main[p] == M_CONVERTED && !LOCK && !DROP_AFTER)) ->
       main[p] = M_IDLE; normalise(); check() }
  /* MainConvert.  code: into_globalrw ~1941 */
  :: d_step { NOTERM && (main[p] == M_START || main[p] == M_START_DG) && SCEN_CONV && coll[p] == C_NONE ->
       main[p] = M_CONVERTING; coll[p] = C_CONV; pc[p] = CVSTART; normalise(); check() }
  /* MainLock(kind).  code: read()/write() ~656/~721: clone into the handle, LockAm to R0 */
  :: d_step { NOTERM && main[p] == M_CONVERTED && LOCK ->
       local_cnt[p]++; total_local[p]++; am_out[p]++; main[p] = M_LOCKWAIT + K_READ;
       n_lock[LKI(p,K_READ)]++; msg_add(); normalise(); check() }
  :: d_step { NOTERM && main[p] == M_CONVERTED && LOCK ->
       local_cnt[p]++; total_local[p]++; am_out[p]++; main[p] = M_LOCKWAIT + K_WRITE;
       n_lock[LKI(p,K_WRITE)]++; msg_add(); normalise(); check() }
  /* MainUnlock: the guard's drop.  code: ~375-398 / ~441-460 */
  :: d_step { NOTERM && (main[p] == M_LOCKED + K_READ || main[p] == M_LOCKED + K_WRITE) ->
       hc = main[p] - M_LOCKED;
       am_out[p]++; guardk[p] = G_NONE; main[p] = M_UNLOCKED;
       n_unlock[LKI(p,hc)]++; msg_add();
       darc_drop(p); normalise(); check() }
  /* Tail: second half of Darc::drop.  code: ~2087-2101, set_dropping ~731, launch_drop! ~2023 */
  :: d_step { NOTERM && tails[p] > 0 ->
       tails[p]--;
       if
       :: local_cnt[p] == 0 ->
          hcur = mode[IX(p,p)];
          if
          :: hcur != MD_DROPPED ->
             mode[IX(p,p)] = MD_DROPPING;
             if
             :: !launched(hcur) ->
                for (hq : 0 .. N-1) {
                  if :: hq != p -> n_mode[MDI(p,hq,MD_DROPPING)]++; msg_add() :: else fi
                }
                assert(coll[p] == C_NONE);
                coll[p] = C_DROP;
                boo_start(p, MD_DROPPED, THR_DROP, 1)
             :: else
             fi
          :: else
          fi
       :: else
       fi;
       normalise(); check() }
  FORQ(HRECV_F, p)
  FORQ(HSEND_T, p)
  HDROP(p,0,0,0) HDROP(p,0,0,1) HDROP(p,0,1,0) HDROP(p,0,1,1)
  HDROP(p,1,0,0) HDROP(p,1,0,1) HDROP(p,1,1,0) HDROP(p,1,1,1)
  /* Upgrade1: fast-path check, local_cnt += 1.  code: ~549-560 */
  :: d_step { NOTERM && has_weak[p] && !wupg[p] && !wtried[p] ->
       if
       :: hdr_rel[p] -> viol = viol | V_HEADER
       :: else ->
          hb = (FIX_H1 && ((wgen[p] & 1) == 1 || generation[p] != wgen[p]));
          if
          :: hb || (FIX_UPG2 && launched(mode[IX(p,p)])) ->
             wtried[p] = 1;
             if :: hb -> SEE(S_UPGRADE_FAIL_GEN) :: else fi
          :: else ->
             local_cnt[p]++; total_local[p]++; wupg[p] = 1
          fi;
          normalise()
       fi;
       check() }
  /* Upgrade2: re-check valid and the generation; success or undo.  code: ~561-575 */
  :: d_step { NOTERM && has_weak[p] && wupg[p] ->
       wupg[p] = 0; wtried[p] = 1;
       hb = (!FIX_H1 || generation[p] == wgen[p]);
       if
       :: valid[p] && hb && !(FIX_UPG2 && launched(mode[IX(p,p)])) ->
#ifdef SEEN
          if
          :: coll[p] == C_DROP && !(pc[p] >= BAWAITALL && pc[p] <= BBAR0W) -> SEE(S_UPGRADE_AFTER_CONSENSUS)
          :: else
          fi;
#endif
          SEE(S_UPGRADE_OK);
          hl_add(p, wver[p], HOPS, 1)
       :: else ->
          /* code: ~570-575 undo: a plain fetch_sub, without Darc::drop's tail */
          if :: local_cnt[p] == 0 -> viol = viol | V_UNDERFLOW :: else -> local_cnt[p]-- fi;
          if :: !hb -> SEE(S_UPGRADE_FAIL_GEN) :: else fi
       fi;
       normalise(); check() }
  /* WeakDrop.  code: ~581-596 */
  :: d_step { NOTERM && has_weak[p] && !wupg[p] ->
       has_weak[p] = 0; wgen[p] = 0; wver[p] = 0; wtried[p] = 0;
       if
       :: hdr_rel[p] || weak_cnt[p] == 0 -> viol = viol | V_HEADER
       :: else ->
          weak_cnt[p]--;
          if :: weak_cnt[p] == 0 -> hdr_rel[p] = 1 :: else fi;
          normalise()
       fi;
       check() }
  od
}

/* ------------------------------------------------------------------------------------------- Coll(p) */
#define WTARGET(p) (pc[p] == BWAITORIG -> b_orig[p] : (pc[p] == BWAITSTATE -> b_target[p] : \
                    (pc[p] == BRWAIT -> MD_RESTART : MD_DROPPED)))
#define IS_WAIT(p) (pc[p] == BWAITORIG || pc[p] == BWAITSTATE || pc[p] == BRWAIT || pc[p] == DWAITDROPPED)

proctype Coll(byte p) {
end_coll:
  do
  /* CvStart: generation to odd.  code: block_on_conversion(_unreleased) ~643/~653 */
  :: d_step { NOTERM && pc[p] == CVSTART ->
       if :: FIX_H1 -> generation[p] = generation[p] | 1 :: else fi;
       conv_started[p] = 1;
       boo_start(p, MD_GRW, 1, !FIX_GRWD); normalise(); check() }
  /* await_all.  code: ~944, ~1239 */
  :: d_step { NOTERM && pc[p] == BAWAITALL && am_out[p] == 0 -> pc[p] = BWAITTHR0; normalise(); check() }
  /* threshold waits.  code: ~984, ~1057 */
  :: d_step { NOTERM && (pc[p] == BWAITTHR0 || pc[p] == BWAITTHR) && local_cnt[p] <= b_thr[p] ->
       if :: pc[p] == BWAITTHR0 -> pc[p] = BSENDFIN0 :: else -> pc[p] = BSENDFIN fi; normalise(); check() }
  :: d_step { NOTERM && pc[p] == BSENDFIN0 ->
       send_finished(p); b_widx[p] = 0; pc[p] = BWAITORIG; normalise(); check() }
  /* wait_on_state polling PE widx; DroppedWaitAM's wait for Dropped.  code: ~818-885, ~2381 */
  :: d_step { NOTERM && IS_WAIT(p) && (mode[IX(p,b_widx[p])] == WTARGET(p)
               || (pc[p] == BWAITSTATE && !FIX_C4 && has_restart(p))) ->
       if
       :: mode[IX(p,b_widx[p])] != WTARGET(p) -> restart(p)   /* code: ~874-881 */
       :: else ->
          if
          :: b_widx[p] + 1 < N -> b_widx[p]++
          :: else ->
             if
             :: pc[p] == BWAITORIG -> arrive(p); pc[p] = BBAR0W               /* code: ~1006 */
             :: pc[p] == BWAITSTATE ->
                if
                :: b_last[p] -> arrive(p); pc[p] = BLASTBARW                   /* code: ~1232 */
                :: else -> boo_done(p)
                fi
             :: pc[p] == BRWAIT ->                                             /* code: ~1028, ~1222 */
                broadcast(p, b_orig[p]);
                boo_start(p, b_target[p], b_thr[p], b_last[p])
             :: else -> pc[p] = DINVALIDATE
             fi
          fi
       fi;
       normalise(); check() }
  :: d_step { NOTERM && pc[p] == BBAR0W && can_pass(p) -> loop_top(p); normalise(); check() }
  /* send_finished, barrier 1.  code: ~1060-1063 */
  :: d_step { NOTERM && pc[p] == BSENDFIN -> send_finished(p); arrive(p); pc[p] = BBAR1W; normalise(); check() }
  /* snapshot, put the changed ref counts, barrier 2.  code: ~1070-1110 */
  :: d_step { NOTERM && pc[p] == BBAR1W && can_pass(p) ->
       for (hq : 0 .. N-1) { b_oldref[IX(p,hq)] = total_ref[IX(p,hq)] }
       b_oldlocal[p] = total_local[p]; b_olddist[p] = total_dist[p];
       for (hq : 0 .. N-1) {
         if
         :: b_prev[IX(p,hq)] != b_oldref[IX(p,hq)] ->
            if :: freed[hq] -> viol = viol | V_MAF :: else fi;
            mode_ref[IX(hq,p)] = b_oldref[IX(p,hq)];
            b_out[p] = 1; b_bid[p] = 0
         :: else
         fi
       }
       arrive(p); pc[p] = BBAR2W; normalise(); check() }
  /* the checks, barrier 3.  code: ~1117-1132 */
  :: d_step { NOTERM && pc[p] == BBAR2W && can_pass(p) ->
       hb = b_out[p] || b_oldlocal[p] != total_local[p] || b_olddist[p] != total_dist[p];
       hs = 0;
       for (hq : 0 .. N-1) {
         if :: b_oldref[IX(p,hq)] != total_ref[IX(p,hq)] -> hb = 1 :: else fi;
         hs = hs + mode_ref[IX(p,hq)]
       }
       if :: hs != b_olddist[p] -> hb = 1 :: else fi;
       b_out[p] = hb;
       if :: hb -> b_bid[p] = 0 :: else fi;
       arrive(p); pc[p] = BBAR3W; normalise(); check() }
  /* put barrier_id everywhere, barrier 4.  code: ~1140-1171 */
  :: d_step { NOTERM && pc[p] == BBAR3W && can_pass(p) ->
       for (hq : 0 .. N-1) {
         if :: freed[hq] -> viol = viol | V_MAF :: else fi;
         mode_bar[IX(hq,p)] = b_bid[p]
       }
       arrive(p); pc[p] = BBAR4W; normalise(); check() }
  /* read the barrier_ids, barrier 5.  code: ~1180-1190 */
  :: d_step { NOTERM && pc[p] == BBAR4W && can_pass(p) ->
       for (hq : 0 .. N-1) { if :: !mode_bar[IX(p,hq)] -> b_out[p] = 1 :: else fi }
       b_bid[p] = 1;
       for (hq : 0 .. N-1) { b_prev[IX(p,hq)] = b_oldref[IX(p,hq)] }
       arrive(p); pc[p] = BBAR5W; normalise(); check() }
  /* loop again, or broadcast `state` and the barrier after it.  code: ~1014, ~1205-1207 */
  :: d_step { NOTERM && pc[p] == BBAR5W && can_pass(p) ->
       if
       :: b_out[p] -> SEE(S_CONSENSUS_REPEAT); loop_top(p)
       :: else -> broadcast(p, b_target[p]); arrive(p); pc[p] = BBARFW
       fi;
       normalise(); check() }
  :: d_step { NOTERM && pc[p] == BBARFW && can_pass(p) -> b_widx[p] = 0; pc[p] = BWAITSTATE; normalise(); check() }
  :: d_step { NOTERM && pc[p] == BLASTBARW && can_pass(p) -> boo_done(p); normalise(); check() }
  /* the swap.  code: handle.rs ~1061-1077 */
  :: d_step { NOTERM && pc[p] == CVSWAP ->
       local_cnt[p]++; total_local[p]++; item_ver[p] = 1;
       if :: FIX_H1 -> generation[p]++ :: else fi;
       if
       :: FIX_GRWD -> arrive(p); pc[p] = CVBARW      /* code: handle.rs ~1083 */
       :: else -> conv_return(p)
       fi;
       normalise(); check() }
  :: d_step { NOTERM && pc[p] == CVBARW && can_pass(p) -> conv_return(p); normalise(); check() }
  /* DroppedWaitAM: valid = false.  code: ~2408 */
  :: d_step { NOTERM && pc[p] == DINVALIDATE -> valid[p] = 0; pc[p] = DWAITCOUNTS; normalise(); check() }
  /* the final count wait, the drop hook, free.  code: ~2409-2487 */
  :: d_step { NOTERM && pc[p] == DWAITCOUNTS && dist_cnt[p] == 0 && local_cnt[p] == 0 &&
               !(p == R0 && item_ver[p] == 1 && (readers != 0 || writer != WNONE
#if LOCK_FIFO
                    || fql != 0
#endif
                  )) ->
       if :: refs_exist -> viol = viol | V_FWR :: else fi;
       freed[p] = 1;
       weak_cnt[p]--;
       if :: weak_cnt[p] == 0 -> hdr_rel[p] = 1 :: else fi;
       coll[p] = C_NONE; pc[p] = PC_DONE; normalise(); check() }
  /* CollSendFin: send_finished from inside a wait loop.  code: ~833-835, ~2385, ~2411 */
  :: d_step { NOTERM && any_ref(p) &&
               (((pc[p] == BWAITORIG || pc[p] == BWAITSTATE || pc[p] == BRWAIT)
                 && mode[IX(p,b_widx[p])] != WTARGET(p) && local_cnt[p] == b_thr[p])
                || (pc[p] == DWAITDROPPED && mode[IX(p,b_widx[p])] != MD_DROPPED && local_cnt[p] == 0)
                || (pc[p] == DWAITCOUNTS && local_cnt[p] == 0)) ->
       send_finished(p); normalise(); check() }
  /* CollTimeout: wait_on_state(.., reset=true) times out (C4).  code: ~856-873 */
  :: d_step { NOTERM && !FIX_C4 && timeouts_left > 0 && pc[p] == BWAITSTATE &&
               mode[IX(p,b_widx[p])] != b_target[p] ->
       timeouts_left--; restart(p); normalise(); check() }
  od
}

/* ------------------------------------------------------------------------------------------- Net(p) */
/* Deliver an Am: from_network_darc's first increment.  code: ~2580-2625 */
#define DAM(p,f,v,h) :: d_step { NOTERM && n_am[AMI(f,p,v,h)] > 0 -> \
     n_am[AMI(f,p,v,h)]--; nam--; msg_del(); \
     if :: freed[p] -> viol = viol | V_MAF \
        :: !freed[p] && (v) != item_ver[p] -> viol = viol | V_RECV_STALE \
        :: else -> \
           if :: coll[p] == C_DROP -> SEE(S_RECV_DURING_DROP) :: else fi; \
           if :: FIX_C1_ORDER -> local_cnt[p]++; total_local[p]++ \
              :: else -> ref_cnt[IX(p,f)]++; total_ref[IX(p,f)]++ fi; \
           hp_add(p,f,v,h) fi; \
     normalise(); check() }
#define DAM_F(p,f) DAM(p,f,0,0) DAM(p,f,0,1) DAM(p,f,1,0) DAM(p,f,1,1)
/* FinishedAm.  code: ~299-307 */
#define DFIN(p,c) :: d_step { NOTERM && n_fin[FI(p,c)] > 0 -> n_fin[FI(p,c)]--; msg_del(); \
     if :: freed[p] -> viol = viol | V_MAF \
        :: !freed[p] && dist_cnt[p] < (c) -> viol = viol | V_UNDERFLOW \
        :: else -> dist_cnt[p] = dist_cnt[p] - (c) fi; normalise(); check() }
/* a mode put */
#define DMODE(p,f,m) :: d_step { NOTERM && n_mode[MDI(f,p,m)] > 0 -> n_mode[MDI(f,p,m)]--; msg_del(); \
     if :: freed[p] -> viol = viol | V_MAF :: else -> mode[IX(p,f)] = m fi; normalise(); check() }
#define DMODE_F(p,f) DMODE(p,f,MD_DARC) DMODE(p,f,MD_GRW) DMODE(p,f,MD_DROPPING) DMODE(p,f,MD_DROPPED) DMODE(p,f,MD_RESTART)
/* LockAm arrives on R0.  code: LockAm::exec ~260-298 */
#if LOCK_FIFO
#define LOCK_ARRIVE(f,k) lt_on[f] = 1; lt_kind[f] = k; lt_st[f] = 0; \
     if :: fql == 0 && CAN_GRANT(k) -> take_grant(f) :: else -> fq[fql] = f; fql++ fi
#else
#define LOCK_ARRIVE(f,k) lt_on[f] = 1; lt_kind[f] = k; lt_st[f] = 0
#endif
#define DLOCK(p,f,k) :: d_step { NOTERM && p == R0 && n_lock[LKI(f,k)] > 0 -> n_lock[LKI(f,k)]--; msg_del(); \
     if :: freed[R0] -> viol = viol | V_MAF \
        :: !freed[R0] && item_ver[R0] == 0 -> viol = viol | V_LOCK_OLD \
        :: else -> LOCK_ARRIVE(f,k) fi; normalise(); check() }
/* UnlockAm on R0.  code: UnlockAm ~300-337, reader_unlock ~183, writer_unlock ~201 */
#if LOCK_FIFO
#define AFTER_RELEASE grant_waiting()
#else
#define AFTER_RELEASE skip
#endif
#define DUNLOCK(p,f,k) :: d_step { NOTERM && p == R0 && n_unlock[LKI(f,k)] > 0 -> n_unlock[LKI(f,k)]--; msg_del(); \
     if :: freed[R0] -> viol = viol | V_MAF \
        :: !freed[R0] && item_ver[R0] == 0 -> viol = viol | V_LOCK_OLD \
        :: else -> \
           if :: (k) == K_READ && readers == 0 -> viol = viol | V_UNDERFLOW \
              :: (k) == K_READ && readers > 0 -> readers--; AFTER_RELEASE; n_unlockok[f]++; msg_add() \
              :: (k) == K_WRITE && writer != (f) -> viol = viol | V_UNLOCK_MISMATCH \
              :: (k) == K_WRITE && writer == (f) -> writer = WNONE; AFTER_RELEASE; n_unlockok[f]++; msg_add() fi \
     fi; normalise(); check() }
#define DLK_F(p,f) DLOCK(p,f,K_READ) DLOCK(p,f,K_WRITE) DUNLOCK(p,f,K_READ) DUNLOCK(p,f,K_WRITE)

proctype Net(byte p) {
end_net:
  do
  FORQ(DAM_F, p)
  DFIN(p,1) DFIN(p,2) DFIN(p,3) DFIN(p,4)
  FORQ(DMODE_F, p)
  /* the LockAm's return: the lock is granted */
  :: d_step { NOTERM && n_lockok[p] > 0 -> n_lockok[p]--; msg_del();
       assert(main[p] == M_LOCKWAIT + K_READ || main[p] == M_LOCKWAIT + K_WRITE);
       hc = main[p] - M_LOCKWAIT;
       am_out[p]--; main[p] = M_LOCKED + hc; guardk[p] = 1 + hc; SEE(S_LOCK_GRANTED); normalise(); check() }
  :: d_step { NOTERM && n_unlockok[p] > 0 -> n_unlockok[p]--; msg_del(); am_out[p]--; normalise(); check() }
#if LOCK
  FORQ(DLK_F, p)
#endif
  od
}

/* ------------------------------------------------------------------------------------------- LockExec on R0 */
/* The LockAms executing on R0, before GLA-SLOW1: async_writer_lock (~129-145: CAS writer, then wait for readers
 * == 0) and async_reader_lock (~99-123: wait writer free, readers += 1, re-check, back off). */
#define LSTEP(z,f) \
  :: d_step { NOTERM && lt_on[f] && lt_kind[f] == K_WRITE && lt_st[f] == 0 && writer == WNONE -> \
       writer = f; lt_st[f] = 1; normalise(); check() } \
  :: d_step { NOTERM && lt_on[f] && lt_kind[f] == K_WRITE && lt_st[f] == 1 && readers == 0 -> \
       lt_on[f] = 0; lt_kind[f] = 0; lt_st[f] = 0; n_lockok[f]++; msg_add(); normalise(); check() } \
  :: d_step { NOTERM && lt_on[f] && lt_kind[f] == K_READ && lt_st[f] == 0 && writer == WNONE -> \
       readers++; lt_st[f] = 1; normalise(); check() } \
  :: d_step { NOTERM && lt_on[f] && lt_kind[f] == K_READ && lt_st[f] == 1 -> \
       if :: writer == WNONE -> lt_on[f] = 0; lt_kind[f] = 0; lt_st[f] = 0; n_lockok[f]++; msg_add() \
          :: else -> readers--; lt_st[f] = 0 fi; normalise(); check() }

#if LOCK && !LOCK_FIFO
proctype LockExec() {
end_lock:
  do
  FORQ(LSTEP, 0)
  od
}
#endif

/* ------------------------------------------------------------------------------------------- deadlock check */
#ifdef SAFETY_CHECKS
/* No deadlock: a state with no enabled step is a finished one, or one that already violates a property. */
proctype Watchdog() {
end_wd:
  do
  :: atomic { timeout -> REPORT(512, ((viol & VTERM) != 0 || FINISHED)) }
  od
}
#endif

init {
  atomic {
    for (hq : 0 .. N-1) {
      local_cnt[hq] = 1; total_local[hq] = 1; valid[hq] = 1; weak_cnt[hq] = 1
    }
    hq = 0;
    run User(0); run Coll(0); run Net(0);
    run User(1); run Coll(1); run Net(1);
#if N > 2
    run User(2); run Coll(2); run Net(2);
#endif
#if LOCK && !LOCK_FIFO
    run LockExec();
#endif
#ifdef SAFETY_CHECKS
    run Watchdog();
#endif
  }
}

/* ------------------------------------------------------------------------------------------- liveness (LTL) */
#ifndef SAFETY_CHECKS
#define FREED(p) (freed[p])
#define ALLFREED ALLP(FREED)
#define NOHANDLE(p) (main[p] == M_DONE && nh[p] == 0 && !wupg[p])
#define NOHANDLES (ALLP(NOHANDLE) && nam == 0)
#define ALLCONV ALLP(CONVD)
#define LOCKWAIT(p) (main[p] == M_LOCKWAIT + K_READ || main[p] == M_LOCKWAIT + K_WRITE)
#define INBOO(p) (pc[p] >= BAWAITALL && pc[p] <= BRWAIT)
#define INLOOP(p) (pc[p] >= BWAITTHR && pc[p] <= BBAR5W)

/* Every property is checked on the runs without a terminal safety violation ([] SAFE ->): a run that crashes (a
 * message after free, a lock AM on the old item, an underflow, ...) stops there, and that is a safety failure,
 * reported by the safety run, not a liveness one. A free with live references (V_FWR) is not terminal, so its
 * consequences (such as the DARC-UPG2 hang) are still liveness failures here. */
#define SAFE ((viol & VTERM) == 0)
/* (a) drop termination: once every PE's last handle is gone, every PE eventually frees */
ltl drop_term { ([] SAFE) -> [] (NOHANDLES -> <> ALLFREED) }
/* (a') and the program does get there */
ltl drop_done { ([] SAFE) -> <> ALLFREED }
/* (b) conversion termination */
ltl conv_term { ([] SAFE) -> <> ALLCONV }
/* (c) lock progress: every lock request is eventually granted */
ltl lock_prog0 { ([] SAFE) -> [] (LOCKWAIT(0) -> <> !LOCKWAIT(0)) }
ltl lock_prog1 { ([] SAFE) -> [] (LOCKWAIT(1) -> <> !LOCKWAIT(1)) }
#if N > 2
ltl lock_prog2 { ([] SAFE) -> [] (LOCKWAIT(2) -> <> !LOCKWAIT(2)) }
#endif
/* (d) the consensus terminates: every entry into block_on_outstanding_inner is eventually left */
ltl cons_term0 { ([] SAFE) -> [] (INBOO(0) -> <> !INBOO(0)) }
ltl cons_term1 { ([] SAFE) -> [] (INBOO(1) -> <> !INBOO(1)) }
#if N > 2
ltl cons_term2 { ([] SAFE) -> [] (INBOO(2) -> <> !INBOO(2)) }
#endif
/* (d') no infinite repetition of the five-barrier loop */
#if N == 2
ltl loop_fin { ([] SAFE) -> <> [] (!INLOOP(0) && !INLOOP(1)) }
#else
ltl loop_fin { ([] SAFE) -> <> [] (!INLOOP(0) && !INLOOP(1) && !INLOOP(2)) }
#endif
#endif
