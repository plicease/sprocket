// SPDX-License-Identifier: MIT
//! Host side of disk imaging (`docs/imaging.md`): the progress map, the
//! manifest, the log of rereads that disagreed, and the capture that fills
//! an image from a native client's disk, resuming where an earlier run
//! stopped; and the names that `sprocket image --ask` gives new images.

pub mod capture;
pub mod fat;
pub mod manifest;
pub mod map;
pub mod naming;
pub mod reads;
pub mod resume;
