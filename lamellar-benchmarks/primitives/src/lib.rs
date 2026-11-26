//! Celerity - A test crate for benchmarking lamellar-runtime functions using iai and criterion.
//!
//! This crate provides comprehensive benchmarks for the lamellar-runtime API
//! using the iai benchmarking framework for instruction-level analysis and criterion
//! for statistical benchmarking.

pub use lamellar;

/// Simple test function to verify the library structure
pub fn test_function() -> usize {
    42
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_functionality() {
        assert_eq!(test_function(), 42);
    }

    #[test]
    fn seeded_indices_remain_in_the_half_open_range() {
        use rand::{
            SeedableRng,
            distr::{Distribution, Uniform},
            rngs::StdRng,
        };

        let range = Uniform::new(0, 1000usize).expect("nonempty index range");
        let mut first = StdRng::seed_from_u64(42);
        let mut replay = StdRng::seed_from_u64(42);
        let indices: Vec<_> = range.sample_iter(&mut first).take(1000).collect();
        let repeated: Vec<_> = range.sample_iter(&mut replay).take(1000).collect();
        assert_eq!(indices, repeated);
        assert!(indices.iter().all(|&index| index < 1000));
    }
}
