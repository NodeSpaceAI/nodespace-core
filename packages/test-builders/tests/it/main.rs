//! The crate's tests, as one test binary: each builder builds a valid value,
//! and the scan holds the count of full literals outside the builders to a
//! recorded ceiling.

mod builders_test;
mod literal_ceiling_test;
mod scan;
mod scan_test;
