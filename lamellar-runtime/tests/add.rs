// #[test]
// fn array() {
//     let t = trybuild::TestCases::new();
//     t.compile_fail("tests/array/local_only/immutable_borrow.rs");
//     t.compile_fail("tests/array/local_only/clone.rs");
// }

// #[test]
// fn unsafe_array(){

// }
// mod array{
//     mod r#unsafe{
//         mod block{
//             mod put;
//         }
//     }
// }

use assert_cmd::Command;
use serial_test::serial;

mod common;

macro_rules! create_test {
    ( $array:ty, $dist:expr, $elem:ty, $num_pes:expr, $len:expr) => {
        paste::paste! {
            #[test]
            #[serial]
            #[allow(non_snake_case)]
            fn [<$array _ $dist _ $elem _ $num_pes _ $len __ add>](){
                common::ensure_example_built("add_test");
                let profile = common::profile();
                let result = Command::new(format!("./target/{}/examples/add_test",profile))
                    .arg(stringify!($array))
                    .arg($dist)
                    .arg(stringify!($elem))
                    .arg(stringify!($len))
                    .arg("--")
                    .arg("--pes")
                    .arg(format!("{}", $num_pes))
                    .arg("--threads-per-pe")
                    .arg("4")
                    .arg("--timeout")
                    .arg("90")
                    .assert();
                println!("{:?}",result);
                result.stderr("").success();
            }
        }
    };
}

macro_rules! iter_lens{
    ( $array:ty, $dist:expr, $elem:ty, $num_pes:expr, ($($len:expr),*)) =>{
        $(
            // println!("{:?} {:?} {:?} {:?}",stringify!($array),stringify!($elem),stringify!($num_pes),stringify!($len));
            create_test!($array,$dist,$elem,$num_pes,$len);
        )*
    }
}

macro_rules! iter_num_pes {
    ( $array:ty, $dist:expr, $elem:ty, ($($num_pes:expr),*), $len:tt) =>{
        $(
            // println!("{:?} {:?} {:?} {:?}",stringify!($array),stringify!($elem),stringify!($num_pes),stringify!($len));
            iter_lens!($array,$dist,$elem,$num_pes,$len);
        )*
    }
}

macro_rules! iter_elem_types {
    ( $array:ty, $dist:expr, ($($elem:ty),*), $num_pes:tt, $len:tt) =>{
        $(
            iter_num_pes!($array,$dist,$elem,$num_pes,$len);
        )*
    }
}

macro_rules! iter_dist_types {
    ( $array:ty, ($($dist:expr),*),  $elem:tt, $num_pes:tt, $len:tt) =>{
        $(
            iter_elem_types!($array,$dist,$elem,$num_pes,$len);
        )*
    }
}

macro_rules! create_add_tests {
    ( ($($array:ty),*), $dist:tt, $elem:tt, $num_pes:tt, $len:tt) =>{
        $(iter_dist_types!($array,$dist,$elem,$num_pes,$len);)*
    }
}

create_add_tests!(
    (UnsafeArray, LocalLockArray, AtomicArray), // (UnsafeArray, AtomicArray, GenericAtomicArray, LocalLockArray),
    ("Block", "Cyclic"),
    // (u8, f64),
    (
        u8, u16, u32, u128, usize, i8, i16, i32, i128, isize, f32, f64
    ),
    (2, 3, 4),
    (4, 19, 128)
);

create_add_tests!(
    (UnsafeArray, LocalLockArray, AtomicArray), // (UnsafeArray, AtomicArray, GenericAtomicArray, LocalLockArray),
    ("Block", "Cyclic"),
    (input),
    (2, 3, 4),
    (4, 100, 2000)
);

// GlobalLockArray only at small lengths: add_test issues 50 single-element adds per element per PE (len * 50 * 2
// spawned ops per PE), and every single-element op on a GlobalLockArray takes the array's global write lock, so they
// all run one after another across the job (GLA-SLOW1; see the GlobalLockArray docs). The FIFO waiter queue made that
// linear in the op count: len 1000 now takes about 4 s at 2 PEs on shmem, where before it len 100 took ~80 s on two
// nodes and len 1000 did not finish in 15 min. Still, every op here is a serialized lock round trip, so these cases
// stay small (this suite runs hundreds of cases); the other array types cover the large lengths.
create_add_tests!(
    (GlobalLockArray),
    ("Block", "Cyclic"),
    (u8, f64, input),
    (4),
    (4, 9)
);
