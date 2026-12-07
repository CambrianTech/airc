//! Platform adapters for continuum host operations that differ across operating systems.
//! 
//! The goal is to keep `install.rs` (in continuum-core) free of OS branches by delegating
//! platform-specific logic to these adapters. Each adapter module provides the same interface
//! but implements it differently for unix and windows.

pub mod installing_account;
