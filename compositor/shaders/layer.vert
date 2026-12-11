#version 450
// One layer: a rectangle (framebuffer pixels) drawn as a 4-vertex triangle strip, no
// vertex buffer. Vulkan's clip space has y down, like the screen.
layout(push_constant) uniform P {
    vec4 rect;    // x, y, w, h
    vec2 target;  // framebuffer size
    ivec2 tex;    // texture size
    int opaque;
} p;

void main() {
    vec2 c = vec2(gl_VertexIndex & 1, gl_VertexIndex >> 1);
    vec2 pos = p.rect.xy + c * p.rect.zw;
    gl_Position = vec4(pos / p.target * 2.0 - 1.0, 0.0, 1.0);
}
