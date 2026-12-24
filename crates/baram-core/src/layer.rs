include!("layer_header.rs");
include!("layer_geometry.rs");
include!("layer_shapes.rs");
include!("layer_composite.rs");
include!("layer_alpha.rs");

#[cfg(test)]
#[path = "layer_tests.rs"]
mod layer_tests;
