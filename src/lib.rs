#![deny(unsafe_code)]
#![warn(missing_docs)]

//! Zero-copy FIX 4.4 parser/encoder and O(1) pre-trade risk gateway.

pub mod fix;
pub mod gateway;
pub mod risk;
