#!/usr/bin/env bash
# The quality setting at which a GPU encoder keeps as much of a clip as
# x265 `slow` at CRF 18 keeps.
#
# usage: ci/calibrate-encoder.sh FFMPEG CLIP ENCODER CODEC START OUT
#
#   FFMPEG   the ffmpeg that scores, with the xpsnr filter
#   CLIP     a yuv420p or yuv420p10le clip of 10 to 20 seconds
#   ENCODER  nvenc, amf, vulkan, qsv, vaapi or videotoolbox
#   CODEC    hevc, or av1 on nvenc, qsv or vaapi
#   START    the encoder's start for the codec in remuxkit
#   OUT      the folder for the clip's encodes and their logs
#
# x265 `slow` encodes the clip at CRF 15, 18 and 22, and SVT-AV1 at preset
# 4 and CRF 25, the GUI's start for AV1 on the CPU. SVT-AV1 runs at `lp=2`:
# at its own level of parallelism it took 11.5 GB of memory on a 4K clip.
# The encoder encodes the clip at START and at 2 and 4 either side, with
# remuxkit's encoder arguments and frame filters. Every encode keeps the
# clip's depth, as in remuxkit. The script decodes on the CPU, where
# remuxkit decodes on the GPU. So its speeds are not remuxkit's. Each
# encode is scored against the clip by XPSNR, and by VMAF (libvmaf,
# n_subsample=2) where FFMPEG has libvmaf, both in the clip's own format.
# The script prints each encode's size, speed and scores. It then prints
# the settings that match x265 CRF 18's XPSNR and, with libvmaf, its VMAF,
# each with its size against x265's. XPSNR decides the start. VMAF is a
# check, and on a PQ or an HLG clip a loose one, since its model is of
# SDR. A setting is interpolated linearly between the two around it. A
# size is interpolated in its logarithm. The start is the XPSNR match
# rounded toward more quality. Last, the script prints the setting that
# matches SVT-AV1's XPSNR, and how far SVT-AV1 is from x265 CRF 18.
#
# An encode already in OUT is scored again, not encoded again. So one OUT
# makes the x265 and SVT-AV1 encodes once for every encoder swept into it.
# An encode is known by its name alone, so an OUT holds one clip, and a
# change to the arguments needs an OUT of its own.
#
# ENCODE_FFMPEG holds the command that encodes, by default FFMPEG. Set it
# to remuxkit's own ffmpeg, such as "remuxkit-cli --run-ffmpeg", so the
# encoders measured are the ones remuxkit ships. It splits at spaces, as
# ENCODER_DEVICE does, so a path in it can hold no space.
#
# ENCODER_DEVICE holds the arguments that open the encoder's GPU. By
# default Vulkan opens the first GPU that Vulkan lists, and Quick Sync the
# first Intel GPU. VA-API opens /dev/dri/renderD128. remuxkit opens the
# first discrete GPU. So set ENCODER_DEVICE where the two differ, for
# example to "-init_hw_device vulkan=enc:1 -filter_hw_device enc".
#
# ENCODER_EXTRA holds arguments that follow the encoder's, such as
# `-tune uhq`. ENCODER_TAG names the encodes in place of the encoder, ahead
# of the codec. A sweep with ENCODER_EXTRA needs an ENCODER_TAG of its own.
# So does a second GPU swept into one OUT
set -euo pipefail

if [ $# -ne 6 ]; then
    sed -n '5,12p' "$0" | sed 's/^# \{0,1\}//' >&2
    exit 2
fi

ffmpeg=$1 clip=$2 encoder=$3 codec=$4 start=$5 out=$6

encode_ffmpeg=("$ffmpeg")
if [ -n "${ENCODE_FFMPEG:-}" ]; then
    read -r -a encode_ffmpeg <<< "$ENCODE_FFMPEG"
fi

# the listing is read whole, since `grep -q` would end the pipe before
# ffmpeg ends, and `pipefail` would fail the test
if ! filter_list=$("$ffmpeg" -hide_banner -filters); then
    echo "$ffmpeg did not run" >&2
    exit 2
fi
if ! grep -q ' xpsnr ' <<< "$filter_list"; then
    echo "$ffmpeg has no xpsnr filter" >&2
    exit 2
fi
has_libvmaf=
if grep -q ' libvmaf ' <<< "$filter_list"; then
    has_libvmaf=1
fi

# remuxkit encodes a yuv420p picture in 8 bits and any other in 10, in p010
# on a GPU. The two scores compare the encodes with the clip in the clip's
# own format, so a clip of another format would be converted on one side.
# ffmpeg exits 1 with an input alone, so its status stays out of the test
probe=$("$ffmpeg" -hide_banner -nostdin -i "$clip" 2>&1 || true)
cpu_format=$(awk '/Stream #.*: Video: / { sub(/.*: Video: [^,]*, /, ""); sub(/[(,].*/, ""); print; exit }' \
    <<< "$probe")
case $cpu_format in
yuv420p) gpu_format=nv12 hevc_profile=main ;;
yuv420p10le) gpu_format=p010le hevc_profile=main10 ;;
*)
    echo "$clip is ${cpu_format:-not a video}; a clip is yuv420p or yuv420p10le" >&2
    exit 2
    ;;
esac

# Each encoder's `set_encoder_args` sets `encoder_args` to its arguments
# at the setting $1. `higher_keeps_more` is set for a scale on which a
# higher number keeps more of the picture
higher_keeps_more=
case $encoder-$codec in
nvenc-hevc | nvenc-av1)
    device_args=()
    frame_filters=format=$gpu_format
    set_encoder_args() {
        encoder_args=(-c:v "${codec}_nvenc" -preset p7 -tune hq -rc vbr -cq "$1" -b:v 0
            -s12m_tc 0)
    }
    ;;
amf-hevc)
    device_args=()
    frame_filters=format=$gpu_format
    set_encoder_args() {
        encoder_args=(-c:v hevc_amf -rc cqp -qp_i "$1" -qp_p "$1" -quality quality -g 250)
    }
    ;;
vulkan-hevc)
    device_args=(-init_hw_device vulkan=enc -filter_hw_device enc)
    frame_filters=format=$gpu_format,hwupload
    set_encoder_args() {
        encoder_args=(-c:v hevc_vulkan -rc_mode cqp -qp "$1" -quality 0 -tune hq)
    }
    ;;
qsv-hevc)
    device_args=()
    frame_filters=format=$gpu_format
    set_encoder_args() {
        encoder_args=(-c:v hevc_qsv -global_quality "$1")
    }
    ;;
qsv-av1)
    device_args=()
    frame_filters=format=$gpu_format
    set_encoder_args() {
        encoder_args=(-c:v av1_qsv -global_quality "$1" -g 248)
    }
    ;;
vaapi-hevc)
    device_args=(-init_hw_device vaapi=enc:/dev/dri/renderD128 -filter_hw_device enc)
    frame_filters=format=$gpu_format,hwupload
    set_encoder_args() {
        encoder_args=(-c:v hevc_vaapi -global_quality "$1")
    }
    ;;
vaapi-av1)
    device_args=(-init_hw_device vaapi=enc:/dev/dri/renderD128 -filter_hw_device enc)
    frame_filters=format=$gpu_format,hwupload
    set_encoder_args() {
        encoder_args=(-c:v av1_vaapi -rc_mode ICQ -global_quality "$1")
    }
    ;;
videotoolbox-hevc)
    device_args=()
    frame_filters=format=$gpu_format
    higher_keeps_more=1
    set_encoder_args() {
        encoder_args=(-c:v hevc_videotoolbox -q:v "$1" -bf 2 -allow_sw 0 -g 250)
    }
    ;;
*)
    echo "remuxkit has no $codec encode on $encoder" >&2
    exit 2
    ;;
esac

# AMF labels a 10-bit stream Main without `-profile`. Every GPU encoder
# picks AV1's Main itself. Quick Sync's and VA-API's AV1 take no `main10`,
# and NVENC's AV1 takes no `main`
profile_args=()
if [ "$codec" = hevc ]; then
    profile_args=(-profile:v "$hevc_profile")
fi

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

# the codec is in every tag, so the sweeps of two codecs share no encode
tag=${ENCODER_TAG:-$encoder}-$codec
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
    if ! seconds=$({ time "${encode_ffmpeg[@]}" -hide_banner -nostdin -y -v error "$@" \
        "$partial" 2> "$out/$name.encode.log"; } 2>&1); then
        rm -f "$partial"
        echo "the encode $name failed; see $out/$name.encode.log" >&2
        exit 1
    fi

    mv "$partial" "$file"
    echo "$seconds"
}

# Prints the VMAF and the XPSNR of the luma of OUT/NAME.mkv against the
# clip, with `?` for a score the log lacks, such as the VMAF where FFMPEG
# has no libvmaf. Both sides are scored in the clip's format, so neither
# is converted to the other's. Each metric reads the two files in a pass
# of its own. One pass of both took over 6 GB of memory on a 4K clip, and
# XPSNR alone takes 1.5 GB
score() {
    local name=$1
    local log=$out/$name.score.log
    local pair="[0:v]format=$cpu_format,setpts=PTS-STARTPTS[encode];"
    pair+="[1:v:0]format=$cpu_format,setpts=PTS-STARTPTS[clip];[encode][clip]"
    local metrics=(xpsnr)
    if [ -n "$has_libvmaf" ]; then
        metrics+=("libvmaf=n_subsample=2:n_threads=$threads")
    fi

    : > "$log"
    local metric
    for metric in "${metrics[@]}"; do
        if ! "$ffmpeg" -hide_banner -nostdin -i "$out/$name.mkv" -i "$clip" \
            -lavfi "$pair$metric" -f null - 2>> "$log"; then
            echo "the scoring of $name failed; see $log" >&2
            exit 1
        fi
    done

    # grep finds no line of a missing score, and fails
    local vmaf xpsnr
    vmaf=$(grep -o 'VMAF score: [0-9.]*' "$log" | tail -1 | awk '{print $3}') || true
    xpsnr=$(grep -o 'XPSNR  *y: *[0-9.inf]*' "$log" | tail -1 | awk '{print $NF}') || true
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

# Prints the encoder's setting whose score in COLUMN matches the encode
# TARGET's, and its size against TARGET's. COLUMN is 5 for VMAF and 6 for
# XPSNR. With ROUNDED set, it prints the setting alone, rounded toward more
# quality. Where the scores cross the target more than once, the crossing
# on the side of more quality is taken
setting_matching() {
    local target_name=$1 column=$2 rounded=${3:-}
    awk -v target_name="$target_name" -v c="$column" -v enc="$tag-" -v rounded="$rounded" \
        -v higher_keeps_more="$higher_keeps_more" '
        $1 == target_name && $c != "?" { target = $c; size = $3 }
        index($1, enc) == 1 { n++; s[n] = $2; m[n] = $3; v[n] = $c }
        END {
            found = 0
            for (i = 1; i < n && target != ""; i++) {
                lo = v[i]; hi = v[i + 1]
                if (lo == "?" || hi == "?" || (lo - target) * (hi - target) > 0) continue
                if (hi == lo) t = 0; else t = (target - lo) / (hi - lo)
                setting = s[i] + t * (s[i + 1] - s[i])
                mib = exp(log(m[i]) + t * (log(m[i + 1]) - log(m[i])))
                found = 1
                # the settings run upward, so the first crossing keeps the
                # most on a scale where lower keeps more, and the last on
                # the other
                if (!higher_keeps_more) break
            }
            if (!found) {
                print "outside the sweep"
            } else if (rounded == "") {
                printf "%.1f at %.2fx the bytes\n", setting, mib / size
            } else {
                whole = int(setting)
                if (higher_keeps_more && whole < setting) whole++
                print whole
            }
        }' "$table"
}

# Prints how far SVT-AV1's XPSNR is from x265 CRF 18's, in dB
svt_av1_from_crf18() {
    awk '
        $1 == "x265-slow-crf18" { anchor = $6 }
        $1 == "svtav1-p4-crf25" { svt = $6 }
        END {
            if (anchor == "" || svt == "" || anchor == "?" || svt == "?") print "unknown"
            else printf "%+.2f dB\n", svt - anchor
        }' "$table"
}

: > "$table"
echo "encoding with ${encode_ffmpeg[*]}, the clip in $cpu_format"
echo "name setting MiB fps VMAF XPSNR-Y"
for crf in 15 18 22; do
    name=x265-slow-crf$crf
    seconds=$(encode "$name" -i "$clip" -map 0:v:0 "${timing[@]}" \
        -c:v libx265 -preset slow -crf $crf -pix_fmt "$cpu_format" -dolbyvision 0 \
        -x265-params log-level=error)
    add_row "$name" "$crf" "$seconds"
done

name=svtav1-p4-crf25
seconds=$(encode "$name" -i "$clip" -map 0:v:0 "${timing[@]}" \
    -c:v libsvtav1 -preset 4 -crf 25 -svtav1-params lp=2 -pix_fmt "$cpu_format" -dolbyvision 0)
add_row "$name" 25 "$seconds"

for step in -4 -2 0 2 4; do
    setting=$((start + step))
    name=$tag-$setting
    set_encoder_args "$setting"
    # an empty array expands under `set -u` on bash 3.2 only in this form
    seconds=$(encode "$name" ${device_args[@]+"${device_args[@]}"} -i "$clip" -map 0:v:0 \
        "${timing[@]}" -vf "$frame_filters" "${encoder_args[@]}" \
        ${profile_args[@]+"${profile_args[@]}"} ${extra_args[@]+"${extra_args[@]}"})
    add_row "$name" "$setting" "$seconds"
done

echo
echo "x265 slow CRF 18 is matched by $tag at:"
echo "  by XPSNR: $(setting_matching x265-slow-crf18 6)"
if [ -n "$has_libvmaf" ]; then
    echo "  by VMAF:  $(setting_matching x265-slow-crf18 5)"
else
    echo "  by VMAF:  not scored, as $ffmpeg has no libvmaf"
fi
echo "The start, by XPSNR rounded toward more quality: $(setting_matching x265-slow-crf18 6 rounded)"
echo "SVT-AV1 preset 4 CRF 25 is $(svt_av1_from_crf18) from x265 CRF 18 by XPSNR,"
echo "  and is matched by $tag at $(setting_matching svtav1-p4-crf25 6)"
