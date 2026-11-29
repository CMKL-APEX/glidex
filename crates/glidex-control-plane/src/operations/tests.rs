//! The operations table and the runner's steps, with the test kind (D16),
//! on a store of its own and a clock of the test's.

use super::runner::{Next, advance};
use super::*;
use std::collections::{BTreeMap, HashSet};

const T0: u64 = 1_800_000_000_000;

fn store() -> (tempfile::TempDir, Arc<Db>, Operations) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::create(dir.path().join("g.db")).unwrap());
    let ops = Operations::new(db.clone());
    (dir, db, ops)
}

fn sleep(ms: u64, steps: u32, fail: u32) -> Work {
    Work::Sleep { ms, steps, fail }
}

fn op(id: &str, work: Work, now: u64) -> Op {
    Op::new(
        id.into(),
        work,
        "cluster".into(),
        "api:u1".into(),
        Scope::default(),
        now,
    )
}

/// Steps `id` at `now` until it asks to wait or ends.
fn drive(ops: &Operations, id: &str, now: u64) -> Next {
    loop {
        match advance(ops, id, now).unwrap() {
            Next::Now => continue,
            n => return n,
        }
    }
}

fn get(ops: &Operations, id: &str) -> Op {
    ops.get(id).unwrap().unwrap()
}

#[test]
fn records_are_kept_and_listed_and_a_retried_start_answers_the_running_one() {
    let (_d, _db, ops) = store();
    let (a, new) = ops.begin(&op("a", sleep(10, 2, 0), T0)).unwrap();
    assert!(new);
    assert_eq!(get(&ops, "a"), a);
    // The same work again (D6): the running one, not a second.
    let (b, new) = ops.begin(&op("b", sleep(10, 2, 0), T0 + 1)).unwrap();
    assert!(!new);
    assert_eq!(b.meta.id, "a");
    assert!(ops.get("b").unwrap().is_none());
    // Other work is another operation; newest first.
    let (c, new) = ops.begin(&op("c", sleep(10, 3, 0), T0 + 2)).unwrap();
    assert!(new);
    let ids: Vec<String> = ops.list().unwrap().into_iter().map(|o| o.meta.id).collect();
    assert_eq!(ids, ["c", "a"]);
    assert_eq!(ops.running().unwrap().len(), 2);
    assert_eq!(
        ops.running_on("cluster").unwrap().unwrap().meta.id,
        c.meta.id
    );
    // The record is the envelope of D2, the kind tagged.
    let v = serde_json::to_value(get(&ops, "a")).unwrap();
    assert_eq!(v["spec"]["work"]["kind"], "sleep");
    assert_eq!(v["meta"]["created_by"], "api:u1");
}

#[test]
fn a_run_steps_with_progress_and_ends_done() {
    let (_d, _db, ops) = store();
    ops.begin(&op("a", sleep(100, 3, 0), T0)).unwrap();
    let mut now = T0;
    let mut seen = Vec::new();
    let ended = loop {
        match drive(&ops, "a", now) {
            Next::After(d) => {
                seen.push(get(&ops, "a").status.done);
                now += d.as_millis() as u64;
            }
            Next::Ended(o) => break o,
            n => panic!("{n:?}"),
        }
    };
    assert_eq!(seen, [1, 2, 3]);
    assert_eq!(ended.status.state, State::Done);
    assert_eq!((ended.status.done, ended.status.total), (3, 3));
    assert_eq!(ended.status.message, "slept 3 steps");
    assert_eq!(ended.status.finished_ms, T0 + 300);
    // Ended once: a step after that changes nothing.
    assert_eq!(advance(&ops, "a", now + 1).unwrap(), Next::Over);
    assert_eq!(get(&ops, "a"), *ended);
}

#[test]
fn a_cancel_ends_it_cancelled_at_its_next_step() {
    let (_d, _db, ops) = store();
    ops.begin(&op("a", sleep(1000, 5, 0), T0)).unwrap();
    assert!(matches!(drive(&ops, "a", T0), Next::After(_)));
    let c = ops.cancel("a", "api:u2", T0 + 10).unwrap().unwrap();
    // Still running until the runner ends it (D5).
    assert!(c.cancelling());
    assert_eq!(c.spec.cancel.as_ref().unwrap().by, "api:u2");
    let Next::Ended(o) = advance(&ops, "a", T0 + 20).unwrap() else {
        panic!("not ended")
    };
    assert_eq!(o.status.state, State::Cancelled);
    assert_eq!(o.status.message, "cancelled; stopped after step 1 of 5");
    assert_eq!(o.status.done, 1);
    // A cancel of one that has ended changes nothing.
    let again = ops.cancel("a", "api:u3", T0 + 30).unwrap().unwrap();
    assert_eq!(again, *o);
    assert_eq!(advance(&ops, "a", T0 + 5000).unwrap(), Next::Over);
}

#[test]
fn failed_tries_back_off_in_the_record_then_succeed() {
    let (_d, _db, ops) = store();
    ops.begin(&op("a", sleep(10, 1, 2), T0)).unwrap();
    // Try 1 fails: retried after 1 s.
    assert_eq!(drive(&ops, "a", T0), Next::After(Duration::from_secs(1)));
    let o = get(&ops, "a");
    assert_eq!((o.status.attempts, o.status.next_try_ms), (1, T0 + 1000));
    assert_eq!(o.status.last_error, "step 1 failed");
    // Not before its time, even when asked.
    assert_eq!(
        advance(&ops, "a", T0 + 400).unwrap(),
        Next::After(Duration::from_millis(600))
    );
    // Try 2 fails: 2 s; try 3 goes through.
    assert_eq!(
        drive(&ops, "a", T0 + 1000),
        Next::After(Duration::from_secs(2))
    );
    assert_eq!(get(&ops, "a").status.attempts, 2);
    assert!(matches!(drive(&ops, "a", T0 + 3000), Next::After(_)));
    assert_eq!(get(&ops, "a").status.done, 1);
    let Next::Ended(o) = drive(&ops, "a", T0 + 3010) else {
        panic!()
    };
    assert_eq!((o.status.state, o.status.attempts), (State::Done, 2));
}

#[test]
fn a_deadline_ends_it_failed_and_waits_never_pass_it() {
    let (_d, _db, ops) = store();
    let mut o = op("a", sleep(10, 1, u32::MAX), T0);
    o.spec.deadline_ms = Some(T0 + 1500);
    ops.begin(&o).unwrap();
    assert_eq!(drive(&ops, "a", T0), Next::After(Duration::from_secs(1)));
    // The second backoff (2 s) is cut at the deadline.
    assert_eq!(
        drive(&ops, "a", T0 + 1000),
        Next::After(Duration::from_millis(500))
    );
    let Next::Ended(o) = drive(&ops, "a", T0 + 1500) else {
        panic!()
    };
    assert_eq!(o.status.state, State::Failed);
    assert!(
        o.status
            .message
            .starts_with("deadline passed; stopped after step 0 of 1")
            && o.status
                .message
                .contains("2 failed tries, the last: step 1 failed"),
        "{}",
        o.status.message
    );
}

#[test]
fn finished_operations_are_pruned_after_a_week() {
    let (_d, _db, ops) = store();
    ops.begin(&op("a", sleep(1, 1, 0), T0)).unwrap();
    ops.begin(&op("b", sleep(1, 2, 0), T0)).unwrap();
    let mut now = T0;
    while !matches!(drive(&ops, "a", now), Next::Ended(_)) {
        now += 1;
    }
    let week = KEEP.as_millis() as u64;
    assert_eq!(ops.prune(now + week).unwrap(), 0);
    assert_eq!(ops.prune(now + week + 1).unwrap(), 1);
    // The running one stays.
    let ids: Vec<String> = ops.list().unwrap().into_iter().map(|o| o.meta.id).collect();
    assert_eq!(ids, ["b"]);
}

#[test]
fn a_row_of_an_unknown_kind_is_left_out() {
    let (_d, db, ops) = store();
    ops.begin(&op("a", sleep(1, 1, 0), T0)).unwrap();
    let mut v = serde_json::to_value(get(&ops, "a")).unwrap();
    v["meta"]["id"] = "z".into();
    v["spec"]["work"] = serde_json::json!({ "kind": "from-the-future" });
    db.write(Origin::Api, |tx| -> Result<(), StoreError> {
        tx.open_table(TableId::Operations.definition())?
            .insert("z", serde_json::to_vec(&v).unwrap().as_slice())?;
        Ok(())
    })
    .unwrap();
    assert_eq!(ops.list().unwrap().len(), 1);
    assert!(ops.get("z").is_err());
}

#[test]
fn ids_are_16_hex_digits() {
    let a = new_id();
    assert_eq!(a.len(), 16);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, new_id());
}

/// xorshift: deterministic pseudo-random numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// What the model knows of an operation.
#[derive(Debug, Default)]
struct Known {
    cancel_asked: bool,
    ends: u32,
    /// The highest progress seen.
    done: u64,
    /// The end seen, once ended.
    end: Option<Op>,
}

/// Starts (repeated ones among them), cancels, failing tries, deadlines,
/// a clock that jumps, and leader changes (the runner opened again over
/// the same store, following what is running then), against a model:
/// at most one running operation per work, each ends exactly once, a
/// cancelled one never runs again, and progress never goes back.
#[test]
fn random_runs_against_a_model() {
    for seed in 1..=12u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, db, mut ops) = store();
        let mut now = T0;
        let mut known: BTreeMap<String, Known> = BTreeMap::new();
        // What this runner follows; a new leader starts from the store.
        let mut following: HashSet<String> = HashSet::new();
        let mut n = 0u32;
        for round in 0..220 {
            match rng.below(100) {
                // A start; few works, so many repeat a running one.
                0..=19 => {
                    let w = sleep(
                        [5, 50][rng.below(2) as usize],
                        1 + rng.below(3) as u32,
                        rng.below(3) as u32,
                    );
                    n += 1;
                    let mut o = op(&format!("op{n}"), w.clone(), now);
                    if rng.below(4) == 0 {
                        o.spec.deadline_ms = Some(now + rng.below(4000));
                    }
                    let running_same: Vec<Op> = ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .filter(|r| r.spec.work == w)
                        .collect();
                    let (got, new) = ops.begin(&o).unwrap();
                    match running_same.first() {
                        Some(r) => {
                            assert!(!new, "seed {seed} round {round}");
                            assert_eq!(got.meta.id, r.meta.id);
                        }
                        None => {
                            assert!(new, "seed {seed} round {round}");
                            known.insert(got.meta.id.clone(), Known::default());
                            following.insert(got.meta.id.clone());
                        }
                    }
                }
                // A cancel of any operation, running or not.
                20..=29 if !known.is_empty() => {
                    let i = rng.below(known.len() as u64) as usize;
                    let id = known.keys().nth(i).unwrap().clone();
                    let before = get(&ops, &id);
                    let after = ops.cancel(&id, "api:u9", now).unwrap().unwrap();
                    let k = known.get_mut(&id).unwrap();
                    if before.running() {
                        k.cancel_asked = true;
                        assert!(after.cancelling());
                    } else {
                        assert_eq!(after, before, "seed {seed}: an end is final");
                    }
                }
                // The clock moves: a little, past a backoff, or far.
                30..=49 => {
                    now += match rng.below(10) {
                        0..=5 => rng.below(60),
                        6..=8 => 1000 + rng.below(2000),
                        _ => 10_000,
                    }
                }
                // A leader change: a runner opened again over the store.
                50..=54 => {
                    ops = Operations::new(db.clone());
                    following = ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .map(|o| o.meta.id)
                        .collect();
                }
                // A step of one this runner follows.
                _ if !following.is_empty() => {
                    let i = rng.below(following.len() as u64) as usize;
                    let id = following.iter().nth(i).unwrap().clone();
                    step_and_check(&ops, &mut known, &mut following, &id, now, seed);
                }
                _ => {}
            }
            check(&ops, &mut known, seed, round);
        }
        // Then everything runs out: each ends exactly once.
        for _ in 0..200 {
            if following.is_empty() {
                break;
            }
            now += 3000;
            let ids: Vec<String> = following.iter().cloned().collect();
            for id in ids {
                step_and_check(&ops, &mut known, &mut following, &id, now, seed);
            }
            check(&ops, &mut known, seed, 0);
        }
        assert!(ops.running().unwrap().is_empty(), "seed {seed}");
        for (id, k) in &known {
            assert_eq!(k.ends, 1, "seed {seed}: {id} ended {} times", k.ends);
        }
        assert_eq!(
            ops.prune(now + KEEP.as_millis() as u64 + 1).unwrap(),
            known.len()
        );
    }
}

fn step_and_check(
    ops: &Operations,
    known: &mut BTreeMap<String, Known>,
    following: &mut HashSet<String>,
    id: &str,
    now: u64,
    seed: u64,
) {
    let next = advance(ops, id, now).unwrap();
    let k = known.get_mut(id).unwrap();
    match next {
        Next::Ended(o) => {
            k.ends += 1;
            match o.status.state {
                State::Cancelled => assert!(k.cancel_asked, "seed {seed}: {o:?}"),
                State::Failed => assert!(
                    !k.cancel_asked && o.past_deadline(now),
                    "seed {seed}: {o:?}"
                ),
                State::Done => {
                    assert!(
                        !k.cancel_asked,
                        "seed {seed}: a cancel asked first wins: {o:?}"
                    );
                    assert_eq!(o.status.done, o.status.total);
                }
                State::Running => panic!("seed {seed}: ended running"),
            }
            k.end = Some(*o);
            following.remove(id);
        }
        Next::Over => {
            assert!(k.end.is_some(), "seed {seed}: {id} over but not ended");
            following.remove(id);
        }
        Next::Now | Next::After(_) => {}
        Next::Act(a) => panic!("seed {seed}: the test kind acts on nothing: {a:?}"),
    }
}

fn check(ops: &Operations, known: &mut BTreeMap<String, Known>, seed: u64, round: u32) {
    let all = ops.list().unwrap();
    let running: Vec<&Op> = all.iter().filter(|o| o.running()).collect();
    for (i, a) in running.iter().enumerate() {
        for b in &running[i + 1..] {
            assert!(
                a.spec.work != b.spec.work,
                "seed {seed} round {round}: two running do the same: {a:?} {b:?}"
            );
        }
    }
    for o in &all {
        let k = known.get_mut(&o.meta.id).unwrap();
        assert!(k.ends <= 1, "seed {seed}: {o:?}");
        match &k.end {
            // An end is final: a cancelled one never runs again.
            Some(end) => assert_eq!(o, end, "seed {seed} round {round}"),
            None => assert!(o.running(), "seed {seed}: ended unseen: {o:?}"),
        }
        assert!(o.status.done >= k.done, "seed {seed}: progress went back");
        k.done = o.status.done;
    }
}
