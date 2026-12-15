// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The only code of the backend that may be `unsafe`: system calls neither std nor nix wraps (mapping a piece of
//! `/dev/mem`, evdev's ioctls). One small function per call, each block with a SAFETY comment; what to read or write,
//! and whether this console allows it, is decided by the caller. Everything with a safe interface (EC ports through
//! `/dev/port`, hidraw, netlink, clocks) stays out of here.
