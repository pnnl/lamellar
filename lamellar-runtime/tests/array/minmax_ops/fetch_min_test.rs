use lamellar::array::prelude::*;

macro_rules! initialize_array {
    (UnsafeArray,$array:ident,$init_val:ident) => {
        unsafe {
            $array
                .dist_iter_mut()
                .for_each(move |x| *x = $init_val)
                .block();
        }
        $array.barrier();
    };
    (AtomicArray,$array:ident,$init_val:ident) => {
        $array
            .dist_iter()
            .for_each(move |x| x.store($init_val))
            .block();
        $array.barrier();
    };
    (LocalLockArray,$array:ident,$init_val:ident) => {
        $array
            .dist_iter_mut()
            .for_each(move |x| *x = $init_val)
            .block();
        $array.barrier();
    };
    (GlobalLockArray,$array:ident,$init_val:ident) => {
        $array
            .dist_iter_mut()
            .for_each(move |x| *x = $init_val)
            .block();
        $array.barrier();
    };
}

macro_rules! check_val {
    (UnsafeArray,$val:expr,$expected:expr,$valid:ident) => {
        // UnsafeArray updates are not guaranteed to be preserved under concurrency, so for testing sake we just say they are valid
    };
    (AtomicArray,$val:expr,$expected:expr,$valid:ident) => {
        if $val != $expected {
            //all updates should be preserved
            $valid = false;
        }
    };
    (LocalLockArray,$val:expr,$expected:expr,$valid:ident) => {
        if $val != $expected {
            $valid = false;
        }
    };
    (GlobalLockArray,$val:expr,$expected:expr,$valid:ident) => {
        if $val != $expected {
            $valid = false;
        }
    };
}

// Method syntax `array.min(idx, val)` resolves to the (zero argument) `min()` reduction on many array types,
// so the single element ops are invoked through the trait path.
macro_rules! single_op {
    (UnsafeArray,$op:ident,$a:expr,$i:expr,$v:expr) => {
        unsafe { UnsafeMinMaxOps::$op(&$a, $i, $v) }
    };
    ($arr:ident,$op:ident,$a:expr,$i:expr,$v:expr) => {
        MinMaxOps::$op(&$a, $i, $v)
    };
}

macro_rules! onesided_iter {
    (GlobalLockArray,$array:ident) => {
        $array.read_lock().block().onesided_iter()
    };
    ($arraytype:ident,$array:ident) => {
        $array.onesided_iter()
    };
}

macro_rules! fetch_min_test{
    ($array:ident, $t:ty, $len:expr, $dist:ident) =>{
       {
            let world = lamellar::LamellarWorldBuilder::new().build();
            let num_pes = world.num_pes();
            let my_pe = world.my_pe();
            let array_total_len = $len;
            #[allow(unused_mut)]
            let mut success = true;
            let array: $array::<$t> = $array::<$t>::new(world.team(), array_total_len, $dist).block().into();

            let init_val = <$t>::MAX;
            // the value contributed by `pe` for element `idx` (negative for signed/float types, wrapping for unsigned types)
            let val_of = |pe: usize, idx: usize| -> $t { (((idx * 31 + pe * 17 + 7) % 200) as i64 - 100) as $t };
            // the value contributed by `pe` when the same value is applied to every index
            let const_of = |pe: usize| -> $t { (((pe * 13) % 50) as i64 - 25) as $t };
            let expected = |idx: usize| -> $t {
                (0..num_pes).map(|pe| val_of(pe, idx)).fold(init_val, |a, b| if b < a { b } else { a })
            };
            let expected_const = (0..num_pes).map(|pe| const_of(pe)).fold(init_val, |a, b| if b < a { b } else { a });

            //---- single element ops
            initialize_array!($array, array, init_val);
            array.wait_all();
            array.barrier();

            let mut reqs = vec![];
            for idx in 0..array.len(){
                #[allow(unused_unsafe)]
                reqs.push((single_op!($array,fetch_min,array,idx,val_of(my_pe,idx)),idx));
            }
            for (req,idx) in reqs{
                let old = world.block_on(req);
                if old < expected(idx) {
                    eprintln!("old value {:?} is beyond the final value {:?} at idx {:?}",old,expected(idx),idx);
                    success = false;
                }
            }
            array.wait_all();
            array.barrier();
            #[allow(unused_unsafe)]
            for (i,elem) in unsafe {onesided_iter!($array,array).into_iter().enumerate()}{
                check_val!($array,elem,expected(i),success);
                if !success{
                    eprintln!("single op mismatch: idx {:?} got {:?} expected {:?}",i,elem,expected(i));
                    break;
                }
            }
            array.barrier();

            //---- batch: many values, many indices
            initialize_array!($array, array, init_val);
            array.wait_all();
            array.barrier();
            let indices: Vec<usize> = (0..array.len()).collect();
            let vals: Vec<$t> = indices.iter().map(|i| val_of(my_pe,*i)).collect();
            #[allow(unused_unsafe)]
            let olds = world.block_on(unsafe{array.batch_fetch_min(indices.clone(),vals.clone())});
            for (i,old) in olds.into_iter().enumerate(){
                if old < expected(i) {
                    eprintln!("old value {:?} is beyond the final value {:?} at idx {:?}",old,expected(i),i);
                    success = false;
                }
            }
            array.wait_all();
            array.barrier();
            #[allow(unused_unsafe)]
            for (i,elem) in unsafe {onesided_iter!($array,array).into_iter().enumerate()}{
                check_val!($array,elem,expected(i),success);
                if !success{
                    eprintln!("batch op mismatch: idx {:?} got {:?} expected {:?}",i,elem,expected(i));
                    break;
                }
            }
            array.barrier();

            //---- batch: one value, many indices
            initialize_array!($array, array, init_val);
            array.wait_all();
            array.barrier();
            let indices: Vec<usize> = (0..array.len()).collect();
            let my_const = const_of(my_pe);
            #[allow(unused_unsafe)]
            let olds = world.block_on(unsafe{array.batch_fetch_min(indices.clone(),my_const)});
            for (i,old) in olds.into_iter().enumerate(){
                if old < expected_const {
                    eprintln!("old value {:?} is beyond the final value {:?} at idx {:?}",old,expected_const,i);
                    success = false;
                }
            }
            array.wait_all();
            array.barrier();
            #[allow(unused_unsafe)]
            for (i,elem) in unsafe {onesided_iter!($array,array).into_iter().enumerate()}{
                check_val!($array,elem,expected_const,success);
                if !success{
                    eprintln!("one-val batch op mismatch: idx {:?} got {:?} expected {:?}",i,elem,expected_const);
                    break;
                }
            }
            array.barrier();

            //---- sub array
            initialize_array!($array, array, init_val);
            array.wait_all();
            array.barrier();
            let start_i = array_total_len/4;
            let end_i = start_i + std::cmp::max(array_total_len/2,1);
            let end_i = std::cmp::min(end_i,array_total_len);
            let sub_array = array.sub_array(start_i..end_i);
            sub_array.barrier();
            let mut reqs = vec![];
            for idx in 0..sub_array.len(){
                #[allow(unused_unsafe)]
                reqs.push((single_op!($array,fetch_min,sub_array,idx,val_of(my_pe,start_i+idx)),idx));
            }
            for (req,idx) in reqs{
                let old = world.block_on(req);
                if old < expected(start_i+idx) {
                    eprintln!("old value {:?} is beyond the final value {:?} at idx {:?}",old,expected(start_i+idx),idx);
                    success = false;
                }
            }
            sub_array.wait_all();
            sub_array.barrier();
            #[allow(unused_unsafe)]
            for (i,elem) in unsafe {onesided_iter!($array,sub_array).into_iter().enumerate()}{
                check_val!($array,elem,expected(start_i+i),success);
                if !success{
                    eprintln!("sub array op mismatch: idx {:?} got {:?} expected {:?}",i,elem,expected(start_i+i));
                    break;
                }
            }
            sub_array.barrier();

            if !success{
                eprintln!("failed");
            }
        }
    }
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let array = args[1].clone();
    let dist = args[2].clone();
    let elem = args[3].clone();
    let len = args[4].parse::<usize>().unwrap();

    let dist_type = match dist.as_str() {
        "Block" => lamellar::array::Distribution::Block,
        "Cyclic" => lamellar::array::Distribution::Cyclic,
        _ => panic!("unsupported dist type"),
    };

    match array.as_str() {
        "UnsafeArray" => match elem.as_str() {
            "u8" => fetch_min_test!(UnsafeArray, u8, len, dist_type),
            "u16" => fetch_min_test!(UnsafeArray, u16, len, dist_type),
            "u32" => fetch_min_test!(UnsafeArray, u32, len, dist_type),
            "u64" => fetch_min_test!(UnsafeArray, u64, len, dist_type),
            "u128" => fetch_min_test!(UnsafeArray, u128, len, dist_type),
            "usize" => fetch_min_test!(UnsafeArray, usize, len, dist_type),
            "i8" => fetch_min_test!(UnsafeArray, i8, len, dist_type),
            "i16" => fetch_min_test!(UnsafeArray, i16, len, dist_type),
            "i32" => fetch_min_test!(UnsafeArray, i32, len, dist_type),
            "i64" => fetch_min_test!(UnsafeArray, i64, len, dist_type),
            "i128" => fetch_min_test!(UnsafeArray, i128, len, dist_type),
            "isize" => fetch_min_test!(UnsafeArray, isize, len, dist_type),
            "f32" => fetch_min_test!(UnsafeArray, f32, len, dist_type),
            "f64" => fetch_min_test!(UnsafeArray, f64, len, dist_type),
            _ => eprintln!("unsupported element type"),
        },
        "AtomicArray" => match elem.as_str() {
            "u8" => fetch_min_test!(AtomicArray, u8, len, dist_type),
            "u16" => fetch_min_test!(AtomicArray, u16, len, dist_type),
            "u32" => fetch_min_test!(AtomicArray, u32, len, dist_type),
            "u64" => fetch_min_test!(AtomicArray, u64, len, dist_type),
            "u128" => fetch_min_test!(AtomicArray, u128, len, dist_type),
            "usize" => fetch_min_test!(AtomicArray, usize, len, dist_type),
            "i8" => fetch_min_test!(AtomicArray, i8, len, dist_type),
            "i16" => fetch_min_test!(AtomicArray, i16, len, dist_type),
            "i32" => fetch_min_test!(AtomicArray, i32, len, dist_type),
            "i64" => fetch_min_test!(AtomicArray, i64, len, dist_type),
            "i128" => fetch_min_test!(AtomicArray, i128, len, dist_type),
            "isize" => fetch_min_test!(AtomicArray, isize, len, dist_type),
            "f32" => fetch_min_test!(AtomicArray, f32, len, dist_type),
            "f64" => fetch_min_test!(AtomicArray, f64, len, dist_type),
            _ => eprintln!("unsupported element type"),
        },
        "LocalLockArray" => match elem.as_str() {
            "u8" => fetch_min_test!(LocalLockArray, u8, len, dist_type),
            "u16" => fetch_min_test!(LocalLockArray, u16, len, dist_type),
            "u32" => fetch_min_test!(LocalLockArray, u32, len, dist_type),
            "u64" => fetch_min_test!(LocalLockArray, u64, len, dist_type),
            "u128" => fetch_min_test!(LocalLockArray, u128, len, dist_type),
            "usize" => fetch_min_test!(LocalLockArray, usize, len, dist_type),
            "i8" => fetch_min_test!(LocalLockArray, i8, len, dist_type),
            "i16" => fetch_min_test!(LocalLockArray, i16, len, dist_type),
            "i32" => fetch_min_test!(LocalLockArray, i32, len, dist_type),
            "i64" => fetch_min_test!(LocalLockArray, i64, len, dist_type),
            "i128" => fetch_min_test!(LocalLockArray, i128, len, dist_type),
            "isize" => fetch_min_test!(LocalLockArray, isize, len, dist_type),
            "f32" => fetch_min_test!(LocalLockArray, f32, len, dist_type),
            "f64" => fetch_min_test!(LocalLockArray, f64, len, dist_type),
            _ => eprintln!("unsupported element type"),
        },
        "GlobalLockArray" => match elem.as_str() {
            "u8" => fetch_min_test!(GlobalLockArray, u8, len, dist_type),
            "u16" => fetch_min_test!(GlobalLockArray, u16, len, dist_type),
            "u32" => fetch_min_test!(GlobalLockArray, u32, len, dist_type),
            "u64" => fetch_min_test!(GlobalLockArray, u64, len, dist_type),
            "u128" => fetch_min_test!(GlobalLockArray, u128, len, dist_type),
            "usize" => fetch_min_test!(GlobalLockArray, usize, len, dist_type),
            "i8" => fetch_min_test!(GlobalLockArray, i8, len, dist_type),
            "i16" => fetch_min_test!(GlobalLockArray, i16, len, dist_type),
            "i32" => fetch_min_test!(GlobalLockArray, i32, len, dist_type),
            "i64" => fetch_min_test!(GlobalLockArray, i64, len, dist_type),
            "i128" => fetch_min_test!(GlobalLockArray, i128, len, dist_type),
            "isize" => fetch_min_test!(GlobalLockArray, isize, len, dist_type),
            "f32" => fetch_min_test!(GlobalLockArray, f32, len, dist_type),
            "f64" => fetch_min_test!(GlobalLockArray, f64, len, dist_type),
            _ => eprintln!("unsupported element type"),
        },
        _ => eprintln!("unsupported array type"),
    }
}
