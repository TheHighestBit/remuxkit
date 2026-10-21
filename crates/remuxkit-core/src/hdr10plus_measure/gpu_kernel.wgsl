// The constants in capitals that this file does not declare come from
// Rust. gpu_kernel.rs's kernel_source declares them before this file

// What the kernel knows of the frames. gpu_kernel.rs's `Params` fills it
struct Params {
    width: u32,
    height: u32,
    chroma_width: u32,
    chroma_height: u32,
    // How many luma samples a block's side spans
    side: u32,
    block_columns: u32,
    block_rows: u32,
    // How many chunks of `side` columns a row has. The last one can be
    // partial
    chunks: u32,
    // How many columns at each side the pillars' sums keep
    kept_columns: u32,
    widest_pillar: u32,
    // How far chroma sample 0 sits past luma sample 0, across and then
    // down. The unit is half a luma sample
    chroma_across: u32,
    chroma_down: u32,
    // The size in Cb or Cr of one unit of the interpolated chroma
    chroma_scale: f32,
    // The number of the submission. Each submit writes it anew
    frame_number: u32,
}

// What a row of pixels counted
struct RowCounts {
    brightest_unit: u32,
    in_unit_one: u32,
    // The first column above unit 1. NOT_FOUND when there is none
    first_not_black: u32,
    // One past the last column above unit 1
    not_black_end: u32,
    // The sum of the pixels' linear maxRGB
    sum: f32,
    // The sum of the sampled pixels' largest of L', M' and S'
    max_lms_sum: f32,
    max_lms_samples: u32,
}

// What one column of a pillar counted over the rows that are not black
// throughout
struct ColumnCounts {
    pixels: u32,
    in_unit_one: u32,
    sum: f32,
    max_lms_sum: f32,
    max_lms_samples: u32,
}

// What a frame counted as a whole
struct FrameCounts {
    // The number of the submission that counted the frame
    frame_number: atomic<u32>,
    pillar: atomic<u32>,
    // The largest R', G' and B', as f32 bits
    largest_e: array<atomic<u32>, 3>,
    // For each of R, G and B, the largest unit of the pixels whose largest
    // channel it is
    largest_channel_units: array<atomic<u32>, 3>,
    // The largest block mean of the pixels' largest of R', G' and B', as
    // f32 bits
    brightest_block: atomic<u32>,
    // The units of the largest R, G and B
    max_scl: array<atomic<u32>, 3>,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var luma_plane: texture_2d<u32>;
@group(0) @binding(2) var cb_plane: texture_2d<u32>;
@group(0) @binding(3) var cr_plane: texture_2d<u32>;
@group(0) @binding(4) var<storage, read> tables: array<f32>;
@group(0) @binding(5) var<storage, read_write> histogram: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> rows: array<RowCounts>;
@group(0) @binding(7) var<storage, read_write> block_sums: array<u32>;
@group(0) @binding(8) var<storage, read_write> frame_counts: FrameCounts;
// The left pillar's `kept_columns` columns from the side inward, then the
// right pillar's
@group(0) @binding(9) var<storage, read_write> columns: array<ColumnCounts>;
// Each pixel's unit, when WRITE_UNITS is set
@group(0) @binding(10) var<storage, read_write> pixel_units: array<u32>;

// Whether `measure_rows` writes each pixel's unit. Tests set it
override WRITE_UNITS: bool = false;
// How many bits up a sample holds its code. P010's samples hold theirs in
// their top bits
override SAMPLE_SHIFT: u32 = 0u;
// Whether cb_plane holds Cb and Cr in turn, as P010's chroma plane does.
// cr_plane is then bound to the same texture
override CHROMA_INTERLEAVED: bool = false;

const NOT_FOUND: u32 = 0xFFFFFFFFu;

// A sample's 10-bit code, SAMPLE_SHIFT bits up. The bits above it are
// dropped, as max_rgb.rs's `sample_code` drops them
fn ten_bit_code(sample: u32) -> u32 {
    return (sample >> SAMPLE_SHIFT) & (TEN_BIT_CODES - 1u);
}

fn luma_code(x: u32, y: u32) -> u32 {
    return ten_bit_code(textureLoad(luma_plane, vec2(x, y), 0).r);
}

// The Cb and Cr codes of the chroma sample in column `x` and row `y`
fn chroma_codes(x: u32, y: u32) -> vec2<u32> {
    let at = vec2(x, y);
    if CHROMA_INTERLEAVED {
        let cb_cr = textureLoad(cb_plane, at, 0);
        return vec2(ten_bit_code(cb_cr.r), ten_bit_code(cb_cr.g));
    }

    let cb = textureLoad(cb_plane, at, 0).r;
    let cr = textureLoad(cr_plane, at, 0).r;

    return vec2(ten_bit_code(cb), ten_bit_code(cr));
}

// The two chroma samples a luma sample lies between in one direction, as
// max_rgb.rs's `ChromaNeighbours` finds them
struct ChromaNeighbours {
    first: u32,
    second: u32,
    // The second sample's weight in quarters
    second_weight: u32,
}

fn chroma_neighbours(position: u32, offset: u32, count: u32) -> ChromaNeighbours {
    let quarters = i32(2u * position) - i32(offset);
    // an arithmetic shift and a mask round toward minus infinity, as
    // `div_euclid` and `rem_euclid` do
    let first = quarters >> 2u;
    let last = i32(count) - 1;

    return ChromaNeighbours(
        u32(clamp(first, 0, last)),
        u32(clamp(first + 1, 0, last)),
        u32(quarters & 3),
    );
}

// The Cb and Cr at a luma sample, times 16. Integers, so they are the CPU's
// exactly
fn interpolated_chroma(across: ChromaNeighbours, down: ChromaNeighbours) -> vec2<u32> {
    let first_weight = 4u - down.second_weight;
    let first_column = first_weight * chroma_codes(across.first, down.first)
        + down.second_weight * chroma_codes(across.first, down.second);
    let second_column = first_weight * chroma_codes(across.second, down.first)
        + down.second_weight * chroma_codes(across.second, down.second);

    return (4u - across.second_weight) * first_column + across.second_weight * second_column;
}

// ST 2084's EOTF of `e`, from pq.rs's table of cubics
fn eotf(e: f32) -> f32 {
    if e <= EOTF_BLACK {
        return 0.0;
    }

    let x = e * f32(EOTF_STEPS);
    let step = min(u32(x), EOTF_STEPS - 1u);
    let t = x - f32(step);
    let at = EOTF_TABLE + 4u * step;

    return tables[at] + t * (tables[at + 1u] + t * (tables[at + 2u] + t * tables[at + 3u]));
}

// `linear` in units of 0.00001, rounded up, as scene_statistics.rs's
// `units_up` rounds it
fn units_up(linear: f32) -> u32 {
    let units = max(linear * f32(LARGEST_UNIT), 0.0);
    let whole = u32(units);

    return min(whole + select(0u, 1u, f32(whole) < units), LARGEST_UNIT);
}

// ST 2084's inverse EOTF of `linear`, from pq.rs's table of pieces
fn inverse_eotf(linear: f32) -> f32 {
    if linear >= 1.0 {
        return 1.0;
    }
    if linear <= 0.0 {
        return LMS_BLACK;
    }

    let bits = bitcast<u32>(linear);
    let exponent = bits >> 23u;
    if exponent < FIRST_OCTAVE_EXPONENT {
        let y = pow(linear, M1);
        return pow((C1 + C2 * y) / (1.0 + C3 * y), M2);
    }

    let octave = exponent - FIRST_OCTAVE_EXPONENT;
    let piece = (bits >> FRACTION_BITS) & ((1u << PIECE_BITS) - 1u);
    let fraction = f32(bits & ((1u << FRACTION_BITS) - 1u)) / f32(1u << FRACTION_BITS);
    let at = INVERSE_TABLE + 2u * ((octave << PIECE_BITS) | piece);

    return tables[at] + fraction * tables[at + 1u];
}

// Row `row` of the matrix from linear R, G and B to L, M and S, times `rgb`
fn lms_component(row: u32, rgb: vec3<f32>) -> f32 {
    let at = LMS_MATRIX + 3u * row;
    return tables[at] * rgb.r + tables[at + 1u] * rgb.g + tables[at + 2u] * rgb.b;
}

// The largest of L', M' and S' of the pixel with linear R, G and B `rgb`,
// as max_lms.rs's `max_lms_e` finds it
fn max_lms_e(rgb: vec3<f32>) -> f32 {
    let l = lms_component(0u, rgb);
    let m = lms_component(1u, rgb);
    let s = lms_component(2u, rgb);

    return inverse_eotf(max(max(l, m), s));
}

// Whether the L1 average samples the pixel in column `x` of row `y`
fn is_sampled(x: u32, y: u32) -> bool {
    let first = (FIRST_SAMPLED_COLUMNS >> ((y & 3u) * 4u)) & 15u;
    return (x & 3u) == first;
}

// A pixel as max_rgb.rs's `convert_columns` converts it
struct Pixel {
    // R', G' and B', clipped to [0, 1]
    rgb: vec3<f32>,
    // The largest of R', G' and B'
    max_e: f32,
    // The linear value of `max_e`
    linear: f32,
    units: u32,
    luma: u32,
}

fn pixel(x: u32, y: u32, down: ChromaNeighbours) -> Pixel {
    let luma = luma_code(x, y);
    let across = chroma_neighbours(x, params.chroma_across, params.chroma_width);
    let chroma = interpolated_chroma(across, down);
    let luma_value = tables[luma];
    let cb = (f32(chroma.x) - CHROMA_ZERO) * params.chroma_scale;
    let cr = (f32(chroma.y) - CHROMA_ZERO) * params.chroma_scale;
    let unclipped = vec3(
        luma_value + R_CR * cr,
        luma_value - G_CB * cb - G_CR * cr,
        luma_value + B_CB * cb,
    );
    let rgb = min(max(unclipped, vec3(0.0)), vec3(1.0));
    let max_e = max(max(rgb.r, rgb.g), rgb.b);
    let linear = eotf(max_e);

    return Pixel(rgb, max_e, linear, units_up(linear), luma);
}

// The pixel's largest of L', M' and S'
fn pixel_max_lms_e(p: Pixel) -> f32 {
    return max_lms_e(vec3(eotf(p.rgb.r), eotf(p.rgb.g), eotf(p.rgb.b)));
}

// Each thread's sum of the row's linear maxRGB and of its sampled pixels'
// largest of L', M' and S', for the tree sum
var<workgroup> row_sums: array<vec2<f32>, WORKGROUP_SIZE>;
var<workgroup> row_brightest_unit: atomic<u32>;
var<workgroup> row_in_unit_one: atomic<u32>;
var<workgroup> row_first_not_black: atomic<u32>;
var<workgroup> row_not_black_end: atomic<u32>;
var<workgroup> row_max_lms_samples: atomic<u32>;
var<workgroup> group_in_unit_zero: atomic<u32>;
var<workgroup> group_in_unit_one: atomic<u32>;
// As `frame_counts` holds them
var<workgroup> group_largest_e: array<atomic<u32>, 3>;
var<workgroup> group_largest_channel_units: array<atomic<u32>, 3>;
var<workgroup> group_brightest_block: atomic<u32>;

// One workgroup per row of the shot detector's blocks: `side` rows of
// pixels. The last workgroup also takes the rows that fill no block. A
// thread takes the chunks of `side` columns at its index, its index plus
// WORKGROUP_SIZE, and so on
@compute @workgroup_size(WORKGROUP_SIZE)
fn measure_rows(
    @builtin(workgroup_id) group_id: vec3<u32>,
    @builtin(local_invocation_index) thread: u32,
) {
    let group = group_id.x;
    let side = params.side;
    var block_e: array<f32, MAX_CHUNKS_PER_THREAD>;
    var block_luma: array<u32, MAX_CHUNKS_PER_THREAD>;
    // the thread's pixels in units 0 and 1, over the workgroup's rows
    var pixels_in_unit_zero = 0u;
    var pixels_in_unit_one = 0u;
    var largest = vec3<f32>(0.0);
    var largest_channel_units = vec3<u32>(0u);
    // a run of equal units goes into the histogram in one add
    var run_unit = NOT_FOUND;
    var run_pixels = 0u;

    for (var row_in_group = 0u; row_in_group < side; row_in_group++) {
        let y = group * side + row_in_group;
        if y >= params.height {
            break;
        }

        if thread == 0u {
            atomicStore(&row_brightest_unit, 0u);
            atomicStore(&row_in_unit_one, 0u);
            atomicStore(&row_first_not_black, NOT_FOUND);
            atomicStore(&row_not_black_end, 0u);
            atomicStore(&row_max_lms_samples, 0u);
        }
        workgroupBarrier();

        let down = chroma_neighbours(y, params.chroma_down, params.chroma_height);
        var sum = 0.0;
        var max_lms_sum = 0.0;
        var max_lms_samples = 0u;
        var in_unit_one = 0u;
        var brightest_unit = 0u;
        var first_not_black = NOT_FOUND;
        var not_black_end = 0u;
        for (var chunk_index = 0u; chunk_index < MAX_CHUNKS_PER_THREAD; chunk_index++) {
            let chunk = thread + chunk_index * WORKGROUP_SIZE;
            if chunk >= params.chunks {
                break;
            }

            for (var column = 0u; column < side; column++) {
                let x = chunk * side + column;
                if x >= params.width {
                    break;
                }

                let p = pixel(x, y, down);
                if p.units == 0u {
                    pixels_in_unit_zero += 1u;
                } else if p.units == 1u {
                    in_unit_one += 1u;
                } else {
                    if p.units != run_unit {
                        if run_pixels > 0u {
                            atomicAdd(&histogram[run_unit], run_pixels);
                        }
                        run_unit = p.units;
                        run_pixels = 0u;
                    }
                    run_pixels += 1u;
                    first_not_black = min(first_not_black, x);
                    not_black_end = max(not_black_end, x + 1u);
                }

                brightest_unit = max(brightest_unit, p.units);
                sum += p.linear;
                largest = max(largest, p.rgb);
                let leads = p.rgb == vec3(p.max_e);
                largest_channel_units = max(
                    largest_channel_units,
                    select(vec3(0u), vec3(p.units), leads),
                );
                block_e[chunk_index] += p.max_e;
                block_luma[chunk_index] += p.luma;
                if is_sampled(x, y) {
                    max_lms_sum += pixel_max_lms_e(p);
                    max_lms_samples += 1u;
                }
                if WRITE_UNITS {
                    pixel_units[y * params.width + x] = p.units;
                }
            }
        }

        pixels_in_unit_one += in_unit_one;
        atomicMax(&row_brightest_unit, brightest_unit);
        atomicAdd(&row_in_unit_one, in_unit_one);
        atomicMin(&row_first_not_black, first_not_black);
        atomicMax(&row_not_black_end, not_black_end);
        atomicAdd(&row_max_lms_samples, max_lms_samples);
        row_sums[thread] = vec2(sum, max_lms_sum);
        workgroupBarrier();
        for (var stride = WORKGROUP_SIZE / 2u; stride > 0u; stride >>= 1u) {
            if thread < stride {
                row_sums[thread] += row_sums[thread + stride];
            }
            workgroupBarrier();
        }

        if thread == 0u {
            rows[y] = RowCounts(
                atomicLoad(&row_brightest_unit),
                atomicLoad(&row_in_unit_one),
                atomicLoad(&row_first_not_black),
                atomicLoad(&row_not_black_end),
                row_sums[0].x,
                row_sums[0].y,
                atomicLoad(&row_max_lms_samples),
            );
        }
        workgroupBarrier();
    }

    if run_pixels > 0u {
        atomicAdd(&histogram[run_unit], run_pixels);
    }

    // a block's mean and sum, for the blocks of a row of blocks. A chunk
    // past `block_columns` fills no block
    var brightest_block = 0.0;
    let block_pixels = f32(side * side);
    for (var chunk_index = 0u; chunk_index < MAX_CHUNKS_PER_THREAD; chunk_index++) {
        let chunk = thread + chunk_index * WORKGROUP_SIZE;
        if chunk >= params.block_columns || group >= params.block_rows {
            break;
        }

        block_sums[group * params.block_columns + chunk] = block_luma[chunk_index];
        brightest_block = max(brightest_block, block_e[chunk_index] / block_pixels);
    }

    atomicAdd(&group_in_unit_zero, pixels_in_unit_zero);
    atomicAdd(&group_in_unit_one, pixels_in_unit_one);
    // non-negative floats order as their bits do
    atomicMax(&group_brightest_block, bitcast<u32>(brightest_block));
    for (var channel = 0u; channel < 3u; channel++) {
        atomicMax(&group_largest_e[channel], bitcast<u32>(largest[channel]));
        atomicMax(&group_largest_channel_units[channel], largest_channel_units[channel]);
    }
    workgroupBarrier();

    if thread == 0u {
        atomicAdd(&histogram[0], atomicLoad(&group_in_unit_zero));
        atomicAdd(&histogram[1], atomicLoad(&group_in_unit_one));
        atomicMax(&frame_counts.brightest_block, atomicLoad(&group_brightest_block));
        for (var channel = 0u; channel < 3u; channel++) {
            let largest_e = atomicLoad(&group_largest_e[channel]);
            let channel_units = atomicLoad(&group_largest_channel_units[channel]);
            atomicMax(&frame_counts.largest_e[channel], largest_e);
            atomicMax(&frame_counts.largest_channel_units[channel], channel_units);
        }
    }
}

var<workgroup> narrowest_pillar: atomic<u32>;

// One workgroup. Finds the pillars' width as bars.rs finds it: the
// narrowest black run at either side of the rows that are not black
// throughout. Turns the largest R', G' and B' into MaxSCL's units
@compute @workgroup_size(WORKGROUP_SIZE)
fn find_pillar_and_max_scl(@builtin(local_invocation_index) thread: u32) {
    if thread == 0u {
        atomicStore(&narrowest_pillar, params.kept_columns);
    }
    workgroupBarrier();

    var narrowest = params.kept_columns;
    for (var y = thread; y < params.height; y += WORKGROUP_SIZE) {
        let row = rows[y];
        if row.brightest_unit > BLACK_UNITS {
            let left = min(row.first_not_black, params.kept_columns);
            let right = min(params.width - row.not_black_end, params.kept_columns);
            narrowest = min(narrowest, min(left, right));
        }
    }
    atomicMin(&narrowest_pillar, narrowest);
    workgroupBarrier();

    if thread == 0u {
        atomicStore(&frame_counts.frame_number, params.frame_number);
        let pillar = atomicLoad(&narrowest_pillar);
        atomicStore(&frame_counts.pillar, select(pillar, 0u, pillar > params.widest_pillar));

        // the brightest pixel's unit is among its largest channel's
        // `largest_channel_units`. So the largest MaxSCL is never below the
        // histogram's brightest unit
        for (var channel = 0u; channel < 3u; channel++) {
            let largest_e = bitcast<f32>(atomicLoad(&frame_counts.largest_e[channel]));
            let channel_units = atomicLoad(&frame_counts.largest_channel_units[channel]);
            let units = max(units_up(eotf(largest_e)), channel_units);
            atomicStore(&frame_counts.max_scl[channel], units);
        }
    }
}

// The black pixels of each pillar column over the rows that are not black
// throughout. `id.y` is the side: 0 left, 1 right
@compute @workgroup_size(PILLAR_WORKGROUP_SIZE)
fn sum_pillars(@builtin(global_invocation_id) id: vec3<u32>) {
    let column = id.x;
    let pillar = atomicLoad(&frame_counts.pillar);
    if column >= pillar {
        return;
    }

    let x = select(column, params.width - 1u - column, id.y == 1u);
    var counts = ColumnCounts();
    for (var y = 0u; y < params.height; y++) {
        if rows[y].brightest_unit <= BLACK_UNITS {
            continue;
        }

        let p = pixel(x, y, chroma_neighbours(y, params.chroma_down, params.chroma_height));
        counts.pixels += 1u;
        counts.in_unit_one += select(0u, 1u, p.units == 1u);
        counts.sum += p.linear;
        if is_sampled(x, y) {
            counts.max_lms_sum += pixel_max_lms_e(p);
            counts.max_lms_samples += 1u;
        }
    }

    columns[id.y * params.kept_columns + column] = counts;
}
