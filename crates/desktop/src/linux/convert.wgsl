// A picture of a display, as large as it is wanted, in the NV12 that video encoders take: BT.709 with
// limited range. Each invocation makes a block of four by two pixels, which is two words of brightness
// and one of colour.

struct Part {
    // Where it goes in the whole, in pixels. The left and right edges are multiples of four, the others of two.
    place: vec4<u32>,
    // From a place in the part to one in the picture, both from 0 to 1.
    turn: vec4<f32>,
    origin: vec2<f32>,
    // Samples to take for each pixel, which cover all of the picture that it stands for.
    taps: vec2<u32>,
    // Words from one row to the next, and to the first row of colour.
    stride: u32,
    colour: u32,
}

@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var linear: sampler;
@group(0) @binding(2) var<uniform> part: Part;
@group(0) @binding(3) var<storage, read_write> out: array<u32>;

fn colour_at(pixel: vec2<u32>) -> vec3<f32> {
    var sum = vec3(0.0);
    for (var y = 0u; y < part.taps.y; y++) {
        for (var x = 0u; x < part.taps.x; x++) {
            let inside = (vec2<f32>(vec2(x, y)) + 0.5) / vec2<f32>(part.taps);
            let at = (vec2<f32>(pixel) + inside) / vec2<f32>(part.place.zw);
            let source = vec2(dot(part.turn.xy, at), dot(part.turn.zw, at)) + part.origin;
            sum += textureSampleLevel(picture, linear, source, 0.0).rgb;
        }
    }
    return sum / f32(part.taps.x * part.taps.y);
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let corner = id.xy * vec2(4u, 2u);
    if any(corner >= part.place.zw) {
        return;
    }
    var pairs = array<vec3<f32>, 2>();
    let column = part.place.x / 4u + id.x;
    let row = part.place.y + corner.y;
    for (var y = 0u; y < 2u; y++) {
        var bright = vec4(0.0);
        for (var x = 0u; x < 4u; x++) {
            let rgb = colour_at(corner + vec2(x, y));
            pairs[x / 2u] += rgb / 4.0;
            bright[x] = (16.0 + 219.0 * dot(rgb, vec3(0.2126, 0.7152, 0.0722))) / 255.0;
        }
        out[(row + y) * part.stride + column] = pack4x8unorm(bright);
    }
    var colours = vec4(0.0);
    for (var pair = 0u; pair < 2u; pair++) {
        let rgb = pairs[pair];
        let blue = dot(rgb, vec3(-0.114572, -0.385428, 0.5));
        let red = dot(rgb, vec3(0.5, -0.454153, -0.045847));
        colours[pair * 2u] = (128.0 + 224.0 * blue) / 255.0;
        colours[pair * 2u + 1u] = (128.0 + 224.0 * red) / 255.0;
    }
    out[part.colour + row / 2u * part.stride + column] = pack4x8unorm(colours);
}
