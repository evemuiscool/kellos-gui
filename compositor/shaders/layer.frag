#version 450
// The texel under this pixel, fetched exactly (no filtering): the texture is stretched
// over the rectangle by an integer scale for windows, so pixels stay sharp and match
// the CPU compositor bit for bit.
layout(push_constant) uniform P {
    vec4 rect;
    vec2 target;
    ivec2 tex;
    int opaque;
} p;
layout(set = 0, binding = 0) uniform sampler2D tex;
layout(location = 0) out vec4 o;

void main() {
    vec2 f = (gl_FragCoord.xy - p.rect.xy) * vec2(p.tex) / p.rect.zw;
    ivec2 t = clamp(ivec2(floor(f)), ivec2(0), p.tex - 1);
    vec4 c = texelFetch(tex, t, 0);
    o = p.opaque != 0 ? vec4(c.rgb, 1.0) : c;
}
