#!/usr/bin/env bash
# The quality setting at which a GPU encoder keeps as much of a clip as
# x265 `slow` at CRF 18 keeps.
#
# usage: ci/calibrate-encoder.sh FFMPEG CLIP ENCODER START OUT
#
#   FFMPEG   an ffmpeg with libvmaf and the xpsnr filter
#   CLIP     a 10-bit HEVC clip of 10 to 20 seconds
#   ENCODER  nvenc, amf, vulkan, qsv, vaapi or videotoolbox
#   START    the encoder's start in remuxkit
#   OUT      the folder for the encodes and their logs
#
# x265 `slow` encodes the clip at CRF 15, 18 and 22. The encoder encodes
# it at START and at 2 and 4 either side, with remuxkit's encoder arguments
# and frame filters. The script decodes on the CPU, where remuxkit decodes
# on the GPU. So its speeds are not remuxkit's. Each encode is scored
# against the clip by VMAF (libvmaf, n_subsample=2) and by XPSNR. The
# script prints each encode's size, speed and scores. It then prints two
# settings, each with its size against x265's. One matches x265 CRF 18's
# VMAF. The other matches its XPSNR. A setting is interpolated linearly
# between the two around it. A size is interpolated in its logarithm.
#
# An encode already in OUT is scored again, not encoded again. So one OUT
# makes the x265 encodes once for every encoder swept into it.
#
# ENCODER_DEVICE holds the arguments that open the encoder's GPU. By
# default Vulkan opens the first GPU that Vulkan lists. VA-API opens
# /dev/dri/renderD128. remuxkit opens the first discrete GPU. So set
# ENCODER_DEVICE where the two differ, for example to
# "-init_hw_device vulkan=enc:1 -filter_hw_device enc".
#
# ENCODER_EXTRA holds arguments that follow the encoder's, such as
# `-tune uhq`. ENCODER_TAG names the encodes in place of the encoder. A
# sweep with ENCODER_EXTRA needs an ENCODER_TAG of its own. So does a
# second GPU swept into one OUT
set -euo pipefail

if [ $# -ne 5 ]; then
    sed -n '5,11p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
fi

ffmpeg=$1 clip=$2 encoder=$3 start=$4 out=$5

# Each encoder's `set_encoder_args` sets `encoder_args` to its arguments
# at the setting $1
case $encoder in
nvenc)
    device_args=()
    frame_filters=format=p010le
    set_encoder_args() {
        encoder_args=(-c:v hevc_nvenc -preset p7 -tune hq -rc vbr -cq "$1" -b:v 0
            -s12m_tc 0 -profile:v main10)
    }
    ;;
amf)
    device_args=()
    frame_filters=format=p010le
    set_encoder_args() {
        encoder_args=(-c:v hevc_amf -rc cqp -qp_i "$1" -qp_p "$1" -quality quality -g 250
            -profile:v main10)
    }
    ;;
vulkan)
    device_args=(-init_hw_device vulkan=enc -filter_hw_device enc)
    frame_filters=format=p010le,hwupload
    set_encoder_args() {
        encoder_args=(-c:v hevc_vulkan -rc_mode cqp -qp "$1" -quality 0 -tune hq
            -profile:v main10)
    }
    ;;
qsv)
    device_args=()
    frame_filters=format=p010le
    set_encoder_args() {
        encoder_args=(-c:v hevc_qsv -global_quality "$1" -profile:v main10)
    }
    ;;
vaapi)
    device_args=(-init_hw_device vaapi=enc:/dev/dri/renderD128 -filter_hw_device enc)
    frame_filters=format=p010le,hwupload
    set_encoder_args() {
        encoder_args=(-c:v hevc_vaapi -global_quality "$1" -profile:v main10)
    }
    ;;
videotoolbox)
    device_args=()
    frame_filters=format=p010le
    set_encoder_args() {
        encoder_args=(-c:v hevc_videotoolbox -q:v "$1" -bf 2 -allow_sw 0 -g 250
            -profile:v main10)
    }
    ;;
*)
    echo "unknown encoder: $encoder" >&2
    exit 2
    ;;
esac

if [ -n "${ENCODER_DEVICE:-}" ]; then
    read -r -a device_args <<< "$ENCODER_DEVICE"
fi

extra_args=()
if [ -n "${ENCODER_EXTRA:-}" ]; then
    if [ -z "${ENCODER_TAG:-}" ]; then
        echo "ENCODER_EXTRA needs an ENCODER_TAG" >&2
        exit 2
    fi

    read -r -a extra_args <<< "$ENCODER_EXTRA"
fi

tag=${ENCODER_TAG:-$encoder}
mkdir -p "$out"

# the frames' times stay as the clip has them
timing=(-fps_mode passthrough -enc_time_base demux)

# the `time` keyword prints the seconds alone
TIMEFORMAT=%R

# libvmaf's threads
threads=$(nproc 2> /dev/null || getconf _NPROCESSORS_ONLN 2> /dev/null || echo 4)

# for the fps column
frame_count=$("$ffmpeg" -hide_banner -nostdin -i "$clip" -map 0:v:0 -f null - 2>&1 |
    grep -o 'frame= *[0-9]*' | tail -1 | grep -o '[0-9]*$') ||
    {
        echo "ffmpeg did not decode $clip" >&2
        exit 1
    }

# one row per encode: name, setting, MiB, fps, VMAF, XPSNR
table=$out/$tag.table

# Encodes the clip into OUT/NAME.mkv with the arguments after NAME. Prints
# the seconds the encode took. Prints `-` and encodes nothing when the file
# is there already
encode() {
    local name=$1
    shift
    local file=$out/$name.mkv
    if [ -s "$file" ]; then
        echo -
        return
    fi

    # an encode that fails or is stopped leaves no file under the final name
    local partial=$out/$name.partial.mkv
    local seconds
    if ! seconds=$({ time "$ffmpeg" -hide_banner -nostdin -y -v error "$@" "$partial" \
        2> "$out/$name.encode.log"; } 2>&1); then
        rm -f "$partial"
        echo "the encode $name failed; see $out/$name.encode.log" >&2
        exit 1
    fi

    mv "$partial" "$file"
    echo "$seconds"
}

# Prints the VMAF and the XPSNR of the luma of OUT/NAME.mkv against the
# clip
score() {
    local name=$1
    local graph="[0:v]setpts=PTS-STARTPTS,split[e1][e2];[1:v:0]setpts=PTS-STARTPTS,split[c1][c2];"
    graph+="[e1][c1]libvmaf=n_subsample=2:n_threads=$threads;[e2][c2]xpsnr"
    if ! "$ffmpeg" -hide_banner -nostdin -i "$out/$name.mkv" -i "$clip" -lavfi "$graph" \
        -f null - 2> "$out/$name.score.log"; then
        echo "the scoring of $name failed; see $out/$name.score.log" >&2
        exit 1
    fi

    local vmaf xpsnr
    vmaf=$(grep -o 'VMAF score: [0-9.]*' "$out/$name.score.log" | tail -1 | awk '{print $3}')
    xpsnr=$(grep -o 'XPSNR  *y: *[0-9.inf]*' "$out/$name.score.log" | tail -1 | awk '{print $NF}')
    echo "${vmaf:-?} ${xpsnr:-?}"
}

# Adds the row of OUT/NAME.mkv to the table and prints it. SECONDS is `-`
# for an encode made by an earlier run
add_row() {
    local name=$1 setting=$2 seconds=$3
    local bytes mib fps scores
    bytes=$(wc -c < "$out/$name.mkv")
    mib=$(awk -v b="$bytes" 'BEGIN { printf "%.2f", b / 1048576 }')
    fps=$(awk -v f="$frame_count" -v s="$seconds" \
        'BEGIN { if (s > 0) printf "%.1f", f / s; else print "-" }')
    scores=$(score "$name")
    echo "$name $setting $mib $fps $scores" | tee -a "$table"
}

# Prints the setting whose score in COLUMN matches x265 CRF 18's, and its
# size against x265's. COLUMN is 5 for VMAF and 6 for XPSNR
setting_matching_crf18() {
    local column=$1
    awk -v c="$column" -v enc="$tag-" '
        $1 == "x265-slow-crf18" { target = $c; size = $3 }
        index($1, enc) == 1 { n++; s[n] = $2; m[n] = $3; v[n] = $c }
        END {
            for (i = 1; i < n; i++) {
                lo = v[i]; hi = v[i + 1]
                if ((lo - target) * (hi - target) > 0) continue
                if (hi == lo) t = 0; else t = (target - lo) / (hi - lo)
                setting = s[i] + t * (s[i + 1] - s[i])
                mib = exp(log(m[i]) + t * (log(m[i + 1]) - log(m[i])))
                printf "%.1f at %.2fx the bytes\n", setting, mib / size
                exit
            }
            print "outside the sweep"
        }' "$table"
}

: > "$table"
echo "name setting MiB fps VMAF XPSNR-Y"
for crf in 15 18 22; do
    name=x265-slow-crf$crf
    seconds=$(encode "$name" -i "$clip" -map 0:v:0 "${timing[@]}" \
        -c:v libx265 -preset slow -crf $crf -pix_fmt yuv420p10le -dolbyvision 0 \
        -x265-params log-level=error)
    add_row "$name" "$crf" "$seconds"
done

for step in -4 -2 0 2 4; do
    setting=$((start + step))
    name=$tag-$setting
    set_encoder_args "$setting"
    # an empty array expands under `set -u` on bash 3.2 only in this form
    seconds=$(encode "$name" ${device_args[@]+"${device_args[@]}"} -i "$clip" -map 0:v:0 \
        "${timing[@]}" -vf "$frame_filters" "${encoder_args[@]}" \
        ${extra_args[@]+"${extra_args[@]}"})
    add_row "$name" "$setting" "$seconds"
done

echo
echo "x265 slow CRF 18 is matched by $tag at:"
echo "  by VMAF:  $(setting_matching_crf18 5)"
echo "  by XPSNR: $(setting_matching_crf18 6)"
