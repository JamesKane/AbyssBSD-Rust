// SPDX-License-Identifier: BSD-2-Clause
//! The write-to-run sysctls both vendors' bring-up stages are triggered by.

use alloc::boxed::Box;

/// A sysctl that runs `action` when 1 is written (and shows 0).
pub(crate) fn trigger(
    t: &mut sysctl::Tree,
    node: sysctl::NodeId,
    name: &str,
    description: &str,
    action: impl Fn() -> Result<(), abi::errno::Errno> + Send + Sync + 'static,
) {
    let _ = t.add_writable(
        node,
        sysctl::Number::Auto,
        name,
        description,
        0,
        sysctl::Value::Int(Box::new(|| 0)),
        sysctl::int_writer(move |v| if v == 1 { action() } else { Ok(()) }),
    );
}

/// A sysctl that runs `action` with the number written (and shows 0).
pub(crate) fn trigger_with(
    t: &mut sysctl::Tree,
    node: sysctl::NodeId,
    name: &str,
    description: &str,
    action: impl Fn(i32) -> Result<(), abi::errno::Errno> + Send + Sync + 'static,
) {
    let _ = t.add_writable(
        node,
        sysctl::Number::Auto,
        name,
        description,
        0,
        sysctl::Value::Int(Box::new(|| 0)),
        sysctl::int_writer(action),
    );
}
