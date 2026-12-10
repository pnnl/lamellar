use std::future::poll_fn;
use std::task::Poll;

/// Yield the current task back to the executor once, letting other queued tasks run.
/// Executor independent (wakes itself and returns `Pending` on the first poll).
#[doc(hidden)]
pub async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}
/// Resolves a `RangeBounds<usize>` against a container of `len` elements into `(start, len)`, the form the
/// sub-array and sub-region constructors store.
///
/// Every bound is checked: `start <= end <= len`, and the `+ 1` that turns an inclusive bound into an exclusive
/// one cannot overflow. On failure the function panics with a message that names the range, the container and
/// `what` (for example `"array"` or `"memory region"`). Before this helper existed each constructor computed
/// `end - start` itself and only checked `end <= len`; with an inverted range such as `10..5` the subtraction
/// panics in a debug build but wraps in a release build, giving a sub-array of length 2^64 - 5 (review finding
/// ARR-5). An empty range (`start == end`) is allowed and yields `len == 0`.
#[track_caller]
pub(crate) fn range_to_start_len<R: std::ops::RangeBounds<usize>>(
    range: R,
    len: usize,
    what: &str,
) -> (usize, usize) {
    use std::ops::Bound;
    let start = match range.start_bound() {
        Bound::Included(&i) => i,
        Bound::Excluded(&i) => i
            .checked_add(1)
            .unwrap_or_else(|| panic!("sub-{what} range start bound {i} is out of range")),
        Bound::Unbounded => 0,
    };
    let end = match range.end_bound() {
        Bound::Included(&i) => i
            .checked_add(1)
            .unwrap_or_else(|| panic!("sub-{what} range end bound {i} is out of range")),
        Bound::Excluded(&i) => i,
        Bound::Unbounded => len,
    };
    if start > end {
        panic!("sub-{what} range {start}..{end} is inverted (start > end)");
    }
    if end > len {
        panic!("sub-{what} range {start}..{end} exceeds the {what}'s length {len}");
    }
    (start, end - start)
}

#[cfg(test)]
mod range_tests {
    use super::range_to_start_len;

    #[test]
    fn accepts_every_bound_form() {
        assert_eq!(range_to_start_len(2..5, 10, "array"), (2, 3));
        assert_eq!(range_to_start_len(2..=5, 10, "array"), (2, 4));
        assert_eq!(range_to_start_len(..5, 10, "array"), (0, 5));
        assert_eq!(range_to_start_len(2.., 10, "array"), (2, 8));
        assert_eq!(range_to_start_len(.., 10, "array"), (0, 10));
        assert_eq!(range_to_start_len(..=9, 10, "array"), (0, 10));
    }

    #[test]
    fn empty_ranges_have_zero_length() {
        assert_eq!(range_to_start_len(5..5, 10, "array"), (5, 0));
        assert_eq!(range_to_start_len(10..10, 10, "array"), (10, 0));
        assert_eq!(range_to_start_len(0..0, 0, "array"), (0, 0));
    }

    /// ARR-5: the inverted range that used to wrap to a length of 2^64 - 5 in release builds.
    #[test]
    #[should_panic(expected = "range 10..5 is inverted")]
    fn inverted_range_panics_in_every_profile() {
        let _ = range_to_start_len(10..5, 20, "array");
    }

    #[test]
    #[should_panic(expected = "exceeds the array's length 10")]
    fn end_past_len_panics() {
        let _ = range_to_start_len(3..11, 10, "array");
    }

    #[test]
    #[should_panic(expected = "exceeds the memory region's length 10")]
    fn inclusive_end_at_len_panics() {
        let _ = range_to_start_len(0..=10, 10, "memory region");
    }

    #[test]
    #[should_panic(expected = "end bound 18446744073709551615 is out of range")]
    fn inclusive_bound_at_usize_max_does_not_overflow() {
        let _ = range_to_start_len(0..=usize::MAX, 10, "array");
    }

    /// An exclusive *start* bound at `usize::MAX` is the other `+ 1` that can overflow. `RangeBounds` has no
    /// literal syntax for it, so build the bounds directly.
    #[test]
    #[should_panic(expected = "start bound 18446744073709551615 is out of range")]
    fn excluded_start_at_usize_max_does_not_overflow() {
        use std::ops::Bound;
        let _ = range_to_start_len((Bound::Excluded(usize::MAX), Bound::Unbounded), 10, "array");
    }
}

macro_rules! stats {
    ($expr:expr) => {
        if cfg!(feature = "enable-stats") {
            $expr;
        }
    };
}
macro_rules! print_stats {
    ($expr:expr) => {
        if cfg!(feature = "enable-stats") {
            format!("{:?}", $expr)
        } else {
            format!("")
        }
    };
}

pub(crate) use print_stats;
pub(crate) use stats;

// serialize the trait object F
// #[flame]
// #[cfg(feature = "nightly")]
// pub(crate) fn ser_closure<
//     F: FnOnce() -> T + serde::ser::Serialize + serde::de::DeserializeOwned + 'static,
//     T: any::Any + serde::ser::Serialize + serde::de::DeserializeOwned,
// >(
//     start: F,
// ) -> Vec<u8> {
//     let arg: Vec<u8> = crate::serialize(&start).unwrap();
//     let start: serde_closure::FnOnce<(Vec<u8>,), fn((Vec<u8>,), ()) -> _> = FnOnce!([arg]move||{
//         let arg: Vec<u8> = arg;
//         let closure: F = crate::deserialize(&arg).unwrap();
//         closure()
//     });
//     crate::serialize(&start).unwrap()
// }

// #[cfg(feature = "SocketsBackend")]
// pub(crate) fn parse_slurm() -> Arch {
//     //--------------parse slurm environment variables-----------------
//     let num_locales = match env::var("SLURM_NNODES") {
//         Ok(val) => val.parse::<usize>().unwrap(),
//         Err(_e) => {
//             println!("[LAMELLAR] WARNING: currently only supports slurm envrionments, falling back to single node");
//             1
//         }
//     };

//     let num_pes = match env::var("PMI_SIZE") {
//         Ok(val) => val.parse::<usize>().unwrap(),
//         Err(_e) => {
//             println!("[LAMELLAR] WARNING: currently only supports slurm envrionments, falling back to single node");
//             1
//         }
//     };

//     let my_pe = match env::var("PMI_RANK") {
//         Ok(val) => val.parse::<usize>().unwrap(),
//         Err(_e) => {
//             println!("[LAMELLAR] WARNING: currently only supports slurm envrionments, falling back to single node");
//             0
//         }
//     };

//     let job_id = match env::var("SLURM_JOBID") {
//         Ok(val) => val.parse::<usize>().unwrap(),
//         Err(_e) => 1,
//     };

//     let my_name = match env::var("SLURMD_NODENAME") {
//         Ok(val) => val,
//         Err(_e) => {
//             println!("[LAMELLAR] WARNING: currently only supports slurm envrionments, falling back to single node");
//             String::from("localhost")
//         }
//     };

//     let nodes = match env::var("SLURM_NODELIST") {
//         Ok(val) => val,
//         Err(_e) => {
//             println!("[LAMELLAR] WARNING: currently only supports slurm envrionments, falling back to single node");
//             String::from("localhost")
//         }
//     };

//     let split = nodes.split(']').collect::<Vec<&str>>()[0]
//         .split('[')
//         .collect::<Vec<&str>>();

//     let base = split[0];
//     let mut pe_addrs: Vec<_> = Vec::new();
//     let num_pe_node = num_pes / num_locales;

//     if split.len() > 1 {
//         for node_str in split[1].split(',') {
//             let node_range = node_str.split('-').collect::<Vec<&str>>();
//             if node_range.len() > 1 {
//                 for i in node_range[0].parse::<usize>().unwrap()
//                     ..=node_range[1].parse::<usize>().unwrap()
//                 //..= is inclusive range
//                 {
//                     let nn = format!("{:0width$}", i, width = node_range[0].len());
//                     let tmp = [base, &nn[..]].concat();
//                     if tmp == my_name {
//                         // my_pe = pe_cnt;
//                     }
//                     for _i in 0..num_pe_node {
//                         pe_addrs.push(tmp.clone());
//                         // pe_cnt += 1;
//                     }
//                 }
//             } else {
//                 let tmp = [base, node_range[0]].concat();
//                 if tmp == my_name {
//                     // my_pe = pe_cnt;
//                 }
//                 for _i in 0..num_pe_node {
//                     pe_addrs.push(tmp.clone());
//                     // pe_cnt += 1;
//                 }
//             }
//         }
//     } else {
//         for _i in 0..num_pe_node {
//             pe_addrs.push("localhost".to_string());
//         }
//     }
//     Arch {
//         my_pe: my_pe,
//         num_pes: num_pes,
//         pe_addrs: pe_addrs,
//         job_id: job_id,
//     }
// }

// #[cfg(feature = "SocketsBackend")]
// pub(crate) fn parse_localhost() -> Arch {
//     Arch {
//         my_pe: 0,
//         num_pes: 1,
//         pe_addrs: vec!["localhost".to_string()],
//         job_id: 0,
//     }
// }
