/*
 * The GlobalRwDarc lock protocol alone, with clients that lock and unlock forever (VERIFY-DARC1, phase 2).
 *
 * darc.pml checks the lock inside the conversion and drop protocols, with one lock per PE, so there every
 * request is eventually granted as soon as the program terminates. Starvation needs clients that keep coming
 * back, so this model drops the Darc counters (the lock does not touch them) and keeps only the DistRwLock on
 * team rank 0 with its LockAm / UnlockAm:
 *
 *   - before GLA-SLOW1 (LOCK_FIFO 0), global_rw_darc.rs at 36a9c37d: async_writer_lock (~129-145) CASes `writer`
 *     from free to its PE and then waits for `readers == 0`; async_reader_lock (~99-123) waits for `writer` free,
 *     raises `readers`, re-checks `writer` and backs off (lowers `readers`, starts over) if a writer got in;
 *     reader_unlock lowers `readers`, writer_unlock CASes `writer` back to free (~183, ~201);
 *   - GLA-SLOW1 fix A (LOCK_FIFO 1), commit 0f572e1f: a request that cannot be granted at once, or arrives while
 *     others wait, joins a FIFO queue; every release grants from the front: one writer, or the run of readers at
 *     the head (can_grant / take / grant_waiting).
 *
 * Client i is PE i (client 0 is rank 0 itself; its AMs are local). Each round it sends a LockAm for a read or a
 * write (RMASK / WMASK: which kinds client i may ask for; the checker chooses), waits for the return, holds the
 * guard, drops it (UnlockAm), and waits for the UnlockAm's return. Process Am(i) is the AM task of client i's
 * requests on rank 0: receiving the LockAm, the lock algorithm, the UnlockAm.
 *
 * pids: init 0, Client(i) 1+i, Am(i) 1+N+i (used by the strong-fairness formulas through _last).
 */
#ifndef N
#define N 2
#endif
#ifndef LOCK_FIFO
#define LOCK_FIFO 0
#endif
#ifndef RMASK
#define RMASK 255
#endif
#ifndef WMASK
#define WMASK 255
#endif

#define WNONE 7
/* client states */
#define C_IDLE 0
#define C_REQ_R 1
#define C_REQ_W 2
#define C_HELD_R 3
#define C_HELD_W 4
#define C_REL 5
/* rank-0 task states */
#define A_IDLE 0
#define A_W0 1      /* writer: CAS writer */
#define A_W1 2      /* writer: wait readers == 0 */
#define A_R0 3      /* reader: wait writer free, readers += 1 */
#define A_R1 4      /* reader: re-check writer */
#define A_Q 5       /* FIFO: queued */

byte cst[N];
byte lmsg[N];       /* LockAm in flight: 0 none, 1 read, 2 write */
bit lok[N];         /* its return */
byte umsg[N];       /* UnlockAm in flight: 0 none, 1 read, 2 write */
bit uok[N];
byte ast[N];
byte akind[N];      /* 1 read, 2 write */
byte readers;
byte writer = WNONE;
#if LOCK_FIFO
byte fq[N];
byte fql;
#endif
hidden byte hq;
hidden byte hs;

#define HELD(i) (cst[i] == C_HELD_R || cst[i] == C_HELD_W)
#define NWH ((cst[0] == C_HELD_W) + (cst[1] == C_HELD_W) + (N > 2 && cst[N-1] == C_HELD_W))
#define NRH ((cst[0] == C_HELD_R) + (cst[1] == C_HELD_R) + (N > 2 && cst[N-1] == C_HELD_R))

inline mutex() { assert(NWH == 0 || (NWH == 1 && NRH == 0)) }

proctype Client(byte i) {
end_c:
  do
  :: d_step { cst[i] == C_IDLE && ((RMASK >> i) & 1) -> cst[i] = C_REQ_R; lmsg[i] = 1 }
  :: d_step { cst[i] == C_IDLE && ((WMASK >> i) & 1) -> cst[i] = C_REQ_W; lmsg[i] = 2 }
  :: d_step { (cst[i] == C_REQ_R || cst[i] == C_REQ_W) && lok[i] ->
       lok[i] = 0; cst[i] = cst[i] + 2; mutex() }
  :: d_step { HELD(i) -> umsg[i] = cst[i] - 2; cst[i] = C_REL }
  :: d_step { cst[i] == C_REL && uok[i] -> uok[i] = 0; cst[i] = C_IDLE }
  od
}

#if LOCK_FIFO
#define CAN_GRANT(k) (writer == WNONE && ((k) == 1 || readers == 0))
inline take_grant(j) {
  if :: akind[j] == 1 -> readers++ :: else -> writer = j fi;
  ast[j] = A_IDLE; akind[j] = 0; lok[j] = 1
}
inline grant_waiting() {
  do
  :: fql > 0 && CAN_GRANT(akind[fq[0]]) ->
     hs = fq[0];
     for (hq : 1 .. N-1) { fq[hq-1] = fq[hq] }
     fq[N-1] = 0; fql--;
     take_grant(hs)
  :: else -> break
  od
}
#endif

proctype Am(byte i) {
end_a:
  do
#if LOCK_FIFO
  /* LockAm::exec -> acquire(want) */
  :: d_step { lmsg[i] != 0 && ast[i] == A_IDLE ->
       akind[i] = lmsg[i]; lmsg[i] = 0;
       if
       :: fql == 0 && CAN_GRANT(akind[i]) -> take_grant(i)
       :: else -> ast[i] = A_Q; fq[fql] = i; fql++
       fi }
  /* UnlockAm::exec -> reader_unlock / release_writer, then grant_waiting */
  :: d_step { umsg[i] != 0 ->
       if :: umsg[i] == 1 -> assert(readers > 0); readers--
          :: else -> assert(writer == i); writer = WNONE fi;
       umsg[i] = 0; grant_waiting(); uok[i] = 1 }
#else
  :: d_step { lmsg[i] != 0 && ast[i] == A_IDLE ->
       akind[i] = lmsg[i]; lmsg[i] = 0;
       if :: akind[i] == 1 -> ast[i] = A_R0 :: else -> ast[i] = A_W0 fi }
  /* async_writer_lock: CAS, then wait for the readers */
  :: d_step { ast[i] == A_W0 && writer == WNONE -> writer = i; ast[i] = A_W1 }
  :: d_step { ast[i] == A_W1 && readers == 0 -> ast[i] = A_IDLE; akind[i] = 0; lok[i] = 1 }
  /* async_reader_lock: wait for no writer, increment, re-check, back off */
  :: d_step { ast[i] == A_R0 && writer == WNONE -> readers++; ast[i] = A_R1 }
  :: d_step { ast[i] == A_R1 ->
       if :: writer == WNONE -> ast[i] = A_IDLE; akind[i] = 0; lok[i] = 1
          :: else -> readers--; ast[i] = A_R0 fi }
  :: d_step { umsg[i] != 0 ->
       if :: umsg[i] == 1 -> assert(readers > 0); readers--
          :: else -> assert(writer == i); writer = WNONE fi;
       umsg[i] = 0; uok[i] = 1 }
#endif
  od
}

init {
  atomic {
    run Client(0); run Client(1);
#if N > 2
    run Client(2);
#endif
    run Am(0); run Am(1);
#if N > 2
    run Am(2);
#endif
  }
}

/* --------------------------------------------------------------------------------------------- properties */
#define WAITS(i) (cst[i] == C_REQ_R || cst[i] == C_REQ_W)
#define RWAITS(i) (cst[i] == C_REQ_R)
#define WWAITS(i) (cst[i] == C_REQ_W)
#if N == 2
#define ANYWAIT (WAITS(0) || WAITS(1))
#define ANYHELD (HELD(0) || HELD(1))
#else
#define ANYWAIT (WAITS(0) || WAITS(1) || WAITS(2))
#define ANYHELD (HELD(0) || HELD(1) || HELD(2))
#endif
/* strong fairness for rank 0's task of client j: if it is enabled infinitely often, it moves infinitely often */
#if LOCK_FIFO
#define EN(j) ((lmsg[j] != 0 && ast[j] == A_IDLE) || umsg[j] != 0)
#else
#define EN(j) ((lmsg[j] != 0 && ast[j] == A_IDLE) || (ast[j] == A_W0 && writer == WNONE) || \
               (ast[j] == A_W1 && readers == 0) || (ast[j] == A_R0 && writer == WNONE) || ast[j] == A_R1 || umsg[j] != 0)
#endif
#define SF(j) (([]<> EN(j)) -> ([]<> (_last == 1 + N + j)))
#if N == 2
#define SFALL (SF(0) && SF(1))
#else
#define SFALL (SF(0) && SF(1) && SF(2))
#endif

/* deadlock freedom: while someone waits, someone eventually holds the lock */
ltl dlf { [] (ANYWAIT -> <> ANYHELD) }
/* starvation freedom, per client */
ltl sf0 { [] (WAITS(0) -> <> HELD(0)) }
ltl sf1 { [] (WAITS(1) -> <> HELD(1)) }
#if N > 2
ltl sf2 { [] (WAITS(2) -> <> HELD(2)) }
#endif
/* the same for readers and writers separately */
ltl rsf0 { [] (RWAITS(0) -> <> HELD(0)) }
ltl wsf0 { [] (WWAITS(0) -> <> HELD(0)) }
ltl rsf1 { [] (RWAITS(1) -> <> HELD(1)) }
ltl wsf1 { [] (WWAITS(1) -> <> HELD(1)) }
/* starvation freedom when the requester's own task on rank 0 is strongly fair (pan -f adds weak fairness for every
 * process). Strong fairness of every task at once (SF(0) && SF(1) ...) gives a Buchi automaton of thousands of
 * states; for a starvation counterexample only the starving request's task matters. */
ltl ssf0 { SF(0) -> [] (WAITS(0) -> <> HELD(0)) }
ltl ssf1 { SF(1) -> [] (WAITS(1) -> <> HELD(1)) }
ltl srsf1 { SF(1) -> [] (RWAITS(1) -> <> HELD(1)) }
ltl swsf1 { SF(1) -> [] (WWAITS(1) -> <> HELD(1)) }
#if N > 2
ltl ssf2 { SF(2) -> [] (WAITS(2) -> <> HELD(2)) }
#endif
