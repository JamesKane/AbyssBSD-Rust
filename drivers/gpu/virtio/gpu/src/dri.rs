// SPDX-License-Identifier: BSD-2-Clause
//! Where the graphics library finds which device a node belongs to, as FreeBSD's drm-kmod
//! publishes it: `hw.dri.<unit>.busid` and `.modesetting`, and `dev.drm.<minor>.busid`.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;

/// Publishes `busid` for the card of `unit` (minor `unit`; it does not render).
pub(crate) fn publish(s: &sched::Sleepable, unit: u32, busid: &str) {
    bus::manager().sysctl(s, &mut |t| {
        let root = t.root();
        let node = |t: &mut sysctl::Tree, parent, name: &str, desc: &str| {
            t.child(parent, name)
                .or_else(|| t.add_node(parent, sysctl::Number::Auto, name, desc).ok())
        };
        if let Some(dri) =
            node(t, root, "hw", "").and_then(|hw| node(t, hw, "dri", "Direct rendering devices"))
            && let Ok(n) = t.add_node(
                dri,
                sysctl::Number::Auto,
                &format!("{unit}"),
                "A graphics card",
            )
        {
            let _ = t.add_value(
                n,
                sysctl::Number::Auto,
                "busid",
                "The device's bus address",
                sysctl::Value::Str(Box::new({
                    let busid = String::from(busid);
                    move |out| out.push_str(&busid)
                })),
            );
            let _ = t.add_value(
                n,
                sysctl::Number::Auto,
                "modesetting",
                "Whether the card sets display modes",
                sysctl::Value::Int(Box::new(|| 1)),
            );
        }
        if let Some(n) = node(t, root, "dev", "")
            .and_then(|dev| node(t, dev, "drm", "Direct rendering nodes"))
            .and_then(|drm| node(t, drm, &format!("{unit}"), "A node"))
        {
            let busid = String::from(busid);
            let _ = t.add_value(
                n,
                sysctl::Number::Auto,
                "busid",
                "Its device's bus address",
                sysctl::Value::Str(Box::new(move |out| out.push_str(&busid))),
            );
        }
    });
}
