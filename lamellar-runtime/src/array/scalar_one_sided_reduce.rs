use crate::array::{LamellarByteArray, ScalarType};

/// Runtime tag for the 7 builtin reduction operations.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum BuiltinOp {
    Sum,
    Prod,
    Max,
    Min,
    And,
    Or,
    Xor,
    /// `Sum` where the local reduction may combine the elements in a different order than left to right (see
    /// `reduce_lanes`): exact for integers, may differ in the last bits for floating point
    SumFast,
    /// `Prod`, with the same freedom as `SumFast`
    ProdFast,
}

/// Selects the closure implementing `$op` for scalar type `$ty`. The op set depends
/// on the type class: ints get arithmetic + bitwise, floats arithmetic only,
/// bool bitwise only.
macro_rules! builtin_op_closure {
    (@arith $op:expr, $ty:ty, $msg:literal, [$($extra:tt)*]) => {{
        let closure: fn($ty, $ty) -> $ty = match $op {
            BuiltinOp::Sum | BuiltinOp::SumFast   => |a, b| a + b,
            BuiltinOp::Prod | BuiltinOp::ProdFast => |a, b| a * b,
            BuiltinOp::Max  => |a, b| if a > b { a } else { b },
            BuiltinOp::Min  => |a, b| if a < b { a } else { b },
            $($extra)*
            _ => panic!($msg),
        };
        closure
    }};
    (ints $op:expr, $ty:ty, $msg:literal) => {
        builtin_op_closure!(@arith $op, $ty, $msg, [
            BuiltinOp::And  => |a, b| a & b,
            BuiltinOp::Or   => |a, b| a | b,
            BuiltinOp::Xor  => |a, b| a ^ b,
        ])
    };
    (floats $op:expr, $ty:ty, $msg:literal) => {
        builtin_op_closure!(@arith $op, $ty, $msg, [])
    };
    (bools $op:expr, $ty:ty, $msg:literal) => {{
        let closure: fn($ty, $ty) -> $ty = match $op {
            BuiltinOp::And  => |a, b| a & b,
            BuiltinOp::Or   => |a, b| a | b,
            BuiltinOp::Xor  => |a, b| a ^ b,
            _ => panic!($msg),
        };
        closure
    }};
}

/// Runs the reduction `$op` over `$local` (an `__LamellarLocalData`). Each arm hands `reduce` its own closure, so the per-element
/// operation is inlined into a loop of its own (the compiler can unroll and, for integers, vectorise it). Picking the operation
/// first as a `fn` pointer, as `builtin_op_closure` does, costs an indirect call per element.
macro_rules! reduce_local_by_op {
    (@arith $op:expr, $local:expr, $msg:literal, [$($extra:tt)*]) => {
        match $op {
            BuiltinOp::Sum  => $local.reduce(|a, b| a + b),
            BuiltinOp::Prod => $local.reduce(|a, b| a * b),
            BuiltinOp::SumFast  => $local.reduce_fast(|a, b| a + b),
            BuiltinOp::ProdFast => $local.reduce_fast(|a, b| a * b),
            BuiltinOp::Max  => $local.reduce(|a, b| if a > b { a } else { b }),
            BuiltinOp::Min  => $local.reduce(|a, b| if a < b { a } else { b }),
            $($extra)*
            _ => panic!($msg),
        }
    };
    (ints $op:expr, $local:expr, $msg:literal) => {
        reduce_local_by_op!(@arith $op, $local, $msg, [
            BuiltinOp::And  => $local.reduce(|a, b| a & b),
            BuiltinOp::Or   => $local.reduce(|a, b| a | b),
            BuiltinOp::Xor  => $local.reduce(|a, b| a ^ b),
        ])
    };
    (floats $op:expr, $local:expr, $msg:literal) => {
        // `SumFast`/`ProdFast` (the `sum_fast`/`prod_fast` calls) use eight independent accumulators, so the loop vectorises; the
        // result may differ in the last bits from `Sum`/`Prod`, which fold left to right
        reduce_local_by_op!(@arith $op, $local, $msg, [])
    };
    (bools $op:expr, $local:expr, $msg:literal) => {
        match $op {
            BuiltinOp::And  => $local.reduce(|a, b| a & b),
            BuiltinOp::Or   => $local.reduce(|a, b| a | b),
            BuiltinOp::Xor  => $local.reduce(|a, b| a ^ b),
            _ => panic!($msg),
        }
    };
}

/// Generates `reduce_scalar_local` and `merge_scalar`. Types are grouped by class
/// so each class gets its own set of supported ops; all arms land in a single
/// `match self.scalar_type`.
macro_rules! impl_reduce_scalar_type_match {
    (
        ints: [$($int:ident),* $(,)?],
        floats: [$($float:ident),* $(,)?],
        bools: [$($bool:ident),* $(,)?] $(,)?
    ) => {
        #[expect(unreachable_patterns)] // `_` arm is dead for int types (all 7 ops handled)
        async fn reduce_scalar_local(&self) -> Vec<u8> {
            match self.scalar_type {
                $( ScalarType::$int => impl_reduce_scalar_type_match!(@reduce self, ints, $int), )*
                $( ScalarType::$float => impl_reduce_scalar_type_match!(@reduce self, floats, $float), )*
                $( ScalarType::$bool => impl_reduce_scalar_type_match!(@reduce self, bools, $bool), )*
            }
        }

        #[expect(unreachable_patterns)]
        async fn merge_scalar(&self, left: Vec<u8>, right: Vec<u8>) -> Vec<u8> {
            if left.is_empty() && right.is_empty() {
                Vec::new()
            } else if left.is_empty() {
                right
            } else if right.is_empty() {
                left
            } else {
                match self.scalar_type {
                    $( ScalarType::$int => impl_reduce_scalar_type_match!(@merge self, left, right, ints, $int), )*
                    $( ScalarType::$float => impl_reduce_scalar_type_match!(@merge self, left, right, floats, $float), )*
                    $( ScalarType::$bool => impl_reduce_scalar_type_match!(@merge self, left, right, bools, $bool), )*
                }
            }
        }
    };
    (@reduce $this:ident, $class:ident, $ty:ident) => {{
        let local = $this.data.local_data::<$ty>().await;
        match reduce_local_by_op!($class $this.op, local, "reduce operation not supported") {
            Some(v) => crate::serialize(&v, false).expect("reduce_scalar_local ser res"),
            None => Vec::new(),
        }
    }};
    (@merge $this:ident, $left:ident, $right:ident, $class:ident, $ty:ident) => {{
        let left = crate::deserialize::<$ty>(&$left, false).expect("merge_scalar des left");
        let right = crate::deserialize::<$ty>(&$right, false).expect("merge_scalar des right");
        let closure = builtin_op_closure!($class $this.op, $ty, "merge operation not supported");
        let res = closure(left, right);
        crate::serialize(&res, false).expect("merge_scalar ser res")
    }};
}

/// Single AM struct used for ALL builtin reductions on ALL primitive types.
/// The array type is erased into `LamellarByteArray`; `scalar_type` and `op` tag
/// which concrete type and operation to dispatch at runtime.
#[doc(hidden)]
#[lamellar_impl::AmDataRT(Clone)]
pub(crate) struct ScalarBuiltinReductionAm {
    pub data: LamellarByteArray,
    pub start_pe: usize,
    pub end_pe: usize,
    pub scalar_type: ScalarType,
    pub op: BuiltinOp,
}

impl ScalarBuiltinReductionAm {
    impl_reduce_scalar_type_match! {
        ints: [u8, u16, u32, u64, usize, u128, i8, i16, i32, i64, isize, i128],
        floats: [f32, f64],
        bools: [bool],
    }
}

#[lamellar_impl::rt_am]
impl LamellarAM for ScalarBuiltinReductionAm {
    async fn exec(&self) -> Vec<u8> {
        if self.start_pe == self.end_pe {
            self.reduce_scalar_local().await
        } else {
            let mid_pe = (self.start_pe + self.end_pe) / 2;
            let left = __lamellar_team.spawn_am_pe(
                self.start_pe,
                ScalarBuiltinReductionAm {
                    data: self.data.clone(),
                    start_pe: self.start_pe,
                    end_pe: mid_pe,
                    scalar_type: self.scalar_type,
                    op: self.op,
                },
            );
            let right = __lamellar_team.spawn_am_pe(
                mid_pe + 1,
                ScalarBuiltinReductionAm {
                    data: self.data.clone(),
                    start_pe: mid_pe + 1,
                    end_pe: self.end_pe,
                    scalar_type: self.scalar_type,
                    op: self.op,
                },
            );
            let left_bytes = left.await;
            let right_bytes = right.await;
            self.merge_scalar(left_bytes, right_bytes).await
        }
    }
}

impl ScalarBuiltinReductionAm {
    pub(crate) fn new(data: LamellarByteArray, scalar_type: ScalarType, op: BuiltinOp) -> Self {
        let num_pes = data.team().num_pes() - 1;
        Self {
            data,
            start_pe: 0,
            end_pe: num_pes,
            scalar_type,
            op,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BuiltinOp;
    use crate::array::reduce_lanes;

    #[test]
    #[allow(unreachable_patterns)] // the integer arm of `builtin_op_closure` handles every variant, so its fallback is dead
    fn fast_ops_merge_the_per_pe_results_like_the_plain_ones() {
        // the merge of the partial results of two PEs does not reassociate anything: it is the same closure
        let sum: fn(f64, f64) -> f64 =
            builtin_op_closure!(floats BuiltinOp::SumFast, f64, "unsupported");
        let prod: fn(f64, f64) -> f64 =
            builtin_op_closure!(floats BuiltinOp::ProdFast, f64, "unsupported");
        assert_eq!(sum(1.5, 2.25), 3.75);
        assert_eq!(prod(1.5, 4.0), 6.0);
        let isum: fn(u64, u64) -> u64 =
            builtin_op_closure!(ints BuiltinOp::SumFast, u64, "unsupported");
        let iprod: fn(u64, u64) -> u64 =
            builtin_op_closure!(ints BuiltinOp::ProdFast, u64, "unsupported");
        assert_eq!((isum(40, 2), iprod(21, 2)), (42, 42));
    }

    #[test]
    fn lanes_reduce_matches_a_sequential_fold_for_integers() {
        for len in [0usize, 1, 7, 8, 9, 15, 16, 17, 100, 1003] {
            let v: Vec<u64> = (0..len as u64).map(|i| i * 3 + 1).collect();
            assert_eq!(
                reduce_lanes(&v, |a, b| a + b),
                v.iter().copied().reduce(|a, b| a + b),
                "sum, len {len}"
            );
            assert_eq!(
                reduce_lanes(&v, |a, b| a.max(b)),
                v.iter().copied().reduce(|a, b| a.max(b)),
                "max, len {len}"
            );
        }
    }

    #[test]
    fn lanes_reduce_is_exact_for_floats_whose_partial_sums_are_exact() {
        // small integers: every partial sum is exactly representable, so reassociating cannot change the result
        for len in [0usize, 1, 7, 8, 9, 64, 1001] {
            let v: Vec<f64> = (0..len).map(|i| (i % 5) as f64).collect();
            assert_eq!(
                reduce_lanes(&v, |a, b| a + b),
                v.iter().copied().reduce(|a, b| a + b),
                "len {len}"
            );
        }
    }
}
