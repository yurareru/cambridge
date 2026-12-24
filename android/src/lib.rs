//! CamBridge: a pure-Rust NativeActivity that streams the camera as H.264.
//!
//! Camera2 (NDK) -> SurfaceTexture -> GL (rotate, crop, mirror) -> screen
//! preview + MediaCodec input surface -> TCP :4757. An egui UI edits the
//! settings. Video flows only while the app is in the foreground (Android
//! blocks background camera access without a foreground service).

pub mod geom;
mod icons;
pub mod settings;
pub mod ui;

#[cfg(target_os = "android")]
mod android;
