//! ShaderPaint's GPU side, usable without a window (tests run it on WARP).

pub mod brush;
pub mod canvas_ops;
pub mod compute;
pub mod dds;
pub mod descriptors;
pub mod dxc;
pub mod effect;
pub mod egui_renderer;
pub mod gpu;
pub mod history;
pub mod image_io;
pub mod intellisense;
pub mod language;
pub mod layers;
pub mod mask;
pub mod pipeline;
pub mod project;
pub mod recent;
pub mod settings;
pub mod texture;
pub mod update;
