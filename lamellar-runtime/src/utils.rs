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

/// Checks a transfer of `count` elements starting at `index` against a container of `len` elements and returns the
/// element range it covers, `index..index + count`.
///
/// The transfer must lie inside the container: `index + count <= len`, with the sum computed without overflow. An
/// empty transfer (`count == 0`) is accepted at any `index <= len`, like an empty slice range, and the caller then
/// moves nothing. Before this helper existed the block transfer paths found their last element as
/// `index + count - 1`, which underflows for an empty transfer (review finding ARR-12), and the cyclic paths did not
/// compare the transfer with the length at all, so a transfer on a cyclic sub-array could run past the end of its
/// window into the parent's elements (ARR-6). On failure the function panics with a message that names the transfer,
/// the length and `what` (for example `"array put"`).
#[track_caller]
pub(crate) fn checked_transfer_range(
    index: usize,
    count: usize,
    len: usize,
    what: &str,
) -> std::ops::Range<usize> {
    match index.checked_add(count) {
        Some(end) if end <= len => index..end,
        _ => panic!(
            "{what} of {count} element(s) at index {index} is out of bounds for length {len}"
        ),
    }
}

#[cfg(test)]
mod transfer_range_tests {
    use super::checked_transfer_range;

    #[test]
    fn transfers_inside_the_container_are_accepted() {
        assert_eq!(checked_transfer_range(0, 10, 10, "array get"), 0..10);
        assert_eq!(checked_transfer_range(3, 4, 10, "array get"), 3..7);
        assert_eq!(checked_transfer_range(9, 1, 10, "array get"), 9..10);
    }

    /// ARR-12: an empty transfer is a no-op at any index up to and including the length, also on an empty container.
    #[test]
    fn empty_transfers_are_accepted_up_to_the_length() {
        assert!(checked_transfer_range(0, 0, 10, "array put").is_empty());
        assert!(checked_transfer_range(7, 0, 10, "array put").is_empty());
        assert!(checked_transfer_range(10, 0, 10, "array put").is_empty());
        assert!(checked_transfer_range(0, 0, 0, "array put").is_empty());
    }

    #[test]
    #[should_panic(
        expected = "array get of 0 element(s) at index 11 is out of bounds for length 10"
    )]
    fn empty_transfer_past_the_length_panics() {
        let _ = checked_transfer_range(11, 0, 10, "array get");
    }

    /// ARR-6: ten elements from a three-element window.
    #[test]
    #[should_panic(
        expected = "array get of 10 element(s) at index 0 is out of bounds for length 3"
    )]
    fn transfer_running_past_the_end_panics() {
        let _ = checked_transfer_range(0, 10, 3, "array get");
    }

    #[test]
    #[should_panic(expected = "array put of 1 element(s) at index 0 is out of bounds for length 0")]
    fn any_element_of_an_empty_container_panics() {
        let _ = checked_transfer_range(0, 1, 0, "array put");
    }

    #[test]
    #[should_panic(expected = "out of bounds for length 10")]
    fn wrapping_sum_panics() {
        let _ = checked_transfer_range(usize::MAX, 2, 10, "array get");
    }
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
