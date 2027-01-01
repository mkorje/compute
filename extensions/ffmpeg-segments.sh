# shellcheck shell=bash
# Encode a video in segments that are kept once complete, so that running the
# same command again goes on after the last one, and several jobs can share
# the work. It needs nothing from compute but takes its array index and
# reports progress to it.

usage="usage: ffmpeg-segments [--every SECONDS] [--of JOBS] INPUT OUTPUT [VIDEO OPTION]... [-- OPTION...]

Encode the video of INPUT into OUTPUT with ffmpeg's VIDEO OPTIONs, a segment
at a time, and copy the sound, subtitles and everything else but data, or do
with it what each OPTION after -- says. The VIDEO OPTIONs have to name a codec,
such as -c:v libx265. Complete segments stay in OUTPUT.parts until the end, so
the same command goes on where an earlier one stopped.

  --every SECONDS  How long a segment is at least, 60 by default
  --of JOBS        Encode only the share of this array element, one of JOBS.
                   Join by collecting all .parts in one place and running
                   the command there without this"

die() {
  echo "ffmpeg-segments: $*" >&2
  exit 1
}

every=60
jobs=1
while [[ ${1-} == --* ]]; do
  case $1 in
    --every) every=${2-} ;;
    --of) jobs=${2-} ;;
    --help)
      echo "$usage"
      exit
      ;;
    *) die "unknown option $1" ;;
  esac
  [[ ${2-} =~ ^[1-9][0-9]{0,5}$ ]] || die "$1 needs a whole number"
  shift 2
done
if (($# < 2)); then
  echo "$usage" >&2
  exit 1
fi
input=$1
output=$2
shift 2
options=()
others=()
while (($#)); do
  if [[ $1 == -- ]]; then
    shift
    others=("$@")
    break
  fi
  options+=("$1")
  shift
done
# Without one, ffmpeg would choose by the container of the segments rather than
# by that of the output. The only stream here is the video.
codec=
for option in "${options[@]}"; do
  [[ ! $option =~ ^-((c|codec)(:[vV])?(:0)?|vcodec)$ ]] || codec=1
done
[[ $codec ]] || die "name a video codec after the output, such as -c:v libx265"
index=0
if ((jobs > 1)); then
  index=${COMPUTE_ARRAY_INDEX-none}
  [[ $index =~ ^[0-9]{1,6}$ && $index -lt $jobs ]] ||
    die "--of $jobs needs a job array with the indices 0 to $((jobs - 1))"
fi
[[ -f $input ]] || die "$input is not a file"
# So that no name looks like an option or a URL.
[[ $input == /* ]] || input=$PWD/$input
[[ $output == /* ]] || output=$PWD/$output
source=file:$input
parts=$output.parts

# Remove only what this made, and first the segments, which mean nothing
# without the plan. The mark that the output is complete goes last.
clean() {
  rm -f "$parts"/[0-9]*.segment "$parts"/{wanted,list,source.nut} "$parts"/*.part{,.*}
  rm -f "$parts"/{plan,frames}
  rm -f "$parts/joined"
  rmdir --ignore-fail-on-non-empty "$parts"
}
if [[ -e $output ]]; then
  echo "ffmpeg-segments: $output exists already"
  [[ ! -e $parts/joined ]] || clean
  exit
fi

progress() {
  echo "$*" >>"${COMPUTE_PROGRESS:-/dev/null}"
}
run() {
  ffmpeg -nostdin -hide_banner -loglevel warning "$@"
}
# What ffprobe knows about the format of FILE, such as its start_time.
about() {
  ffprobe -v error -show_entries "format=$2" -of default=nokey=1:noprint_wrappers=1 "$1"
}

# What ffmpeg takes for the start of the input when it uses all that it can
# use, as the last step does. Which streams count differs between formats, so
# look at how far it moves the first packet of the video.
zero() {
  local packet
  packet=$(ffprobe -v error -select_streams V:0 -show_entries packet=pts_time,dts_time \
    -of csv=p=0 "$source" | awk 'NR == 1') || return
  [[ -n $packet ]] || return
  run -i "$source" -map 0:V:0 -c copy -copyinkf -frames:v 1 -f framecrc - \
    -map 0:u -c copy -t 0.001 -f null - |
    awk -F '[ ,:/]+' -v packet="$packet" '
      /^#tb/ { base = $3 / $4 }
      /^#/ { next }
      { split(packet, time, ","); known = time[1] ~ /[0-9]/ }
      { printf "%.6f\n", known ? time[1] - $3 * base : time[2] - $2 * base; exit }
    '
}

# When each frame of FILE's video is shown, in order. The demuxer knows
# without decoding any. Those before the first key frame cannot be decoded,
# and an edit list hides others.
frames() {
  ffprobe -v error -select_streams V:0 -show_entries packet=pts_time,flags -of csv=p=0 "$1" |
    awk -F, '
      $1 == "" { next }
      !seen && $2 !~ /K/ { next }
      !seen { seen = 1; first = $1 }
      $1 == "N/A" || $1 >= first && $2 !~ /D/ { print $1 }
    ' | sort -n
}

# NUT holds any codec and exact times, but knows nothing of colours, which
# some codecs leave to the container. Matroska does, and rounds times to
# milliseconds, so use it where the output will do the same.
case $output in
  *.mkv | *.webm) kind=matroska ;;
  *) kind=nut ;;
esac
# They hold no times below zero, so everything gets ten seconds more there.
later=10

# Whether FILE has the COUNT frames of the source from number FROM on, each
# LATER by so many seconds, or at the same time after the first of them.
# Containers round these to a millisecond, some more than once.
matches() {
  tail -n "+$2" "$parts/frames" | head -n "$3" >"$parts/wanted"
  frames "$1" | paste - "$parts/wanted" | awk -v later="${4-}" '
    NF != 2 { exit 1 }
    NR == 1 && later == "" { later = $1 - $2 }
    { off = $1 - $2 - later }
    off > 0.003 || off < -0.003 { exit 1 }
  '
}

# ffmpeg can seek in formats with an index. Others, such as MPEG-TS, first
# need a copy of the video that it can seek in. That would lose a rotation,
# which they do not have.
video=$source
shifted=0
case $(about "$source" format_name) in
  mov,* | matroska,*) ;;
  *)
    video=file:$parts/source.nut
    shifted=$later
    ;;
esac
split() {
  [[ $video != "$source" && ! -e $parts/source.nut ]] || return 0
  progress "copying the video"
  # ffmpeg closes such gaps in the sound at the end, but not here.
  ffprobe -v error -select_streams V:0 -show_entries packet=dts_time -of csv=p=0 "$source" |
    awk -F, '
      $1 == "" || $1 == "N/A" { next }
      seen && ($1 > last + 10 || $1 < last - 0.1) { exit 1 }
      { seen = 1; last = $1 }
    ' || die "the times in $input jump, as in recordings put together, so remux it first"
  run -y -copyts -i "$source" -map 0:V:0 -c copy -output_ts_offset "$later" \
    -f nut "file:$parts/source.part" ||
    die "cannot copy the video of $input, so try another container"
  sync "$parts/source.part"
  mv "$parts/source.part" "$parts/source.nut"
}

mkdir -p "$parts"
hash=$(b2sum <"$input")
header="# $kind $every ${hash%% *}$( ((${#options[@]} == 0)) || printf ' %q' "${options[@]}")"
if [[ ! -e $parts/plan ]]; then
  for segment in "$parts"/[0-9]*.segment; do
    [[ ! -e $segment ]] ||
      die "$parts has segments but no plan, which says what they are from. Remove it to start over"
  done
  # It could be of another input.
  rm -f "$parts/source.nut"
  split
  frames "$video" >"$parts/frames"
  [[ -s $parts/frames ]] || die "$input has no video"
  ! grep -q N/A "$parts/frames" ||
    die "$input does not say when its frames are shown, so try another container"
  start=$(zero) || start=
  [[ $start =~ ^-?[0-9]+\.[0-9]+$ ]] || die "cannot tell when $input starts"
  # One line for each segment: its number, when it starts, its first frame,
  # how many it has and how long they last. Cut halfway between two frames,
  # so that no rounding moves one to the other side. The input's own key
  # frames do not matter, since ffmpeg decodes from one before the cut.
  {
    echo "$header"
    awk -v every="$every" '
      function segment(end) {
        printf "%05d %.6f %d %d %.6f\n", n++, from, NR - count, count, end - first
      }
      NR == 1 { first = $1; from = $1 - 0.0005 }
      $1 - first >= every {
        segment($1)
        from = ($1 + last) / 2
        first = $1
        count = 0
      }
      { last = $1; count++ }
      END { NR++; segment(last) }
    ' "$parts/frames"
    # How long after the start of the input the first frame comes.
    awk -v zero="$start" -v shifted="$shifted" \
      '{ printf "# %.6f\n", $1 - shifted - zero; exit }' "$parts/frames"
  } >"$parts/plan.part"
  sync "$parts/frames" "$parts/plan.part"
  mv "$parts/plan.part" "$parts/plan"
elif [[ $(head -n 1 "$parts/plan") != "$header" ]]; then
  die "$parts is from another input or other options, so remove it to start over"
fi

# Segments whose pictures differ in size or format cannot be joined. ffmpeg
# scales them to the first size, but only within a segment.
shape=
alike() {
  local new
  new=$(ffprobe -v error -select_streams v:0 -show_entries stream=width,height,pix_fmt \
    -of csv=p=0 "$1")
  [[ $new == "${shape:=$new}" ]] ||
    die "the picture changes from $shape to $new. Set one for all with -vf scale and -pix_fmt"
}

total=$(grep -vc '^#' "$parts/plan")
missing=0
while read -r number from first count _; do
  [[ $number != '#' ]] || continue
  segment=$parts/$number.segment
  if [[ -e $segment ]]; then
    if matches "file:$segment" "$first" "$count" "$later"; then
      alike "file:$segment"
      continue
    fi
    echo "ffmpeg-segments: segment $number is damaged" >&2
  fi
  if ((10#$number % jobs != index)); then
    missing=$((missing + 1))
    continue
  fi
  split
  progress "segment $((10#$number + 1)) of $total"
  # A seek goes by the order in which frames are stored, so it can end at a
  # key frame that follows the first of a segment. Codecs reorder at most 16
  # frames, so seek to twice as many before, and drop those again. The first
  # -ss counts from the start of the file, and the second takes itself off
  # all times. The encoder should not round them to a frame rate.
  early=$(tail -n "+$((first > 32 ? first - 32 : 1))" "$parts/frames" | awk 'NR == 1')
  early=$(awk -v early="$early" -v zero="$(about "$video" start_time)" \
    'BEGIN { printf "%.6f", early - zero - 0.0005 }')
  offset=$(awk -v from="$from" -v later="$later" 'BEGIN { printf "%.6f", from + later }')
  run -y -copyts -ss "$early" -i "$video" -map 0:V:0 -map_metadata -1 \
    -fps_mode passthrough -enc_time_base demux "${options[@]}" \
    -ss "$from" -frames:v "$count" -output_ts_offset "$offset" \
    -f "$kind" "file:$parts/$number.part"
  matches "file:$parts/$number.part" "$first" "$count" "$later" ||
    die "segment $number does not have the frames of the input. The options must keep each at its time.
If they do, try the input in another container"
  alike "file:$parts/$number.part"
  sync "$parts/$number.part"
  mv "$parts/$number.part" "$segment"
done <"$parts/plan"
rm -f "$parts/source.nut"
if ((missing > 0)); then
  progress "encoded a share of $jobs"
  echo "ffmpeg-segments: $missing of $total segments are left to other jobs"
  exit
fi

progress "joining $total segments"
# Say when each starts, which ffmpeg can misjudge for a few frames, and how
# long it lasts, since a file only knows when its last frame starts.
# Round both as the segments are, or many would add up.
digits=6
[[ $kind != matroska ]] || digits=3
awk -v later="$later" -v digits="$digits" '
  function entry(duration) {
    printf "file %s.segment\ninpoint %s\nduration %.6f\n", number, start, duration
  }
  NR == FNR { at[NR] = $1 + later; next }
  /^#/ { next }
  {
    next_start = sprintf("%.*f", digits, at[$3])
    if (number != "") entry(next_start - start)
    number = $1
    start = next_start
    lasts = $5
  }
  END { entry(lasts) }
' "$parts/frames" "$parts/plan" >"$parts/list"
delay=$(tail -n 1 "$parts/plan")
delay=${delay#\# }
name=${output##*/}
joined=$parts/joined.part
# ffmpeg takes the format from the name.
[[ $name != *.* ]] || joined=$parts/joined.part.${name##*.}
# The segments do not know what the track is called.
tags=$(ffprobe -v error -select_streams V:0 -show_entries stream_tags=language,title \
  -of default=noprint_wrappers=1 "$source")
named=()
while IFS= read -r tag; do
  [[ $tag != TAG:* ]] || named+=(-metadata:s:v:0 "${tag#TAG:}")
done <<<"$tags"
# The names in the list are relative to a URL, which $parts might not be.
# For some formats, ffmpeg counts from the first stream that it uses, so use
# them all, if only for nothing. It must not close gaps in the sound either.
(
  cd "$parts" && run -y -f concat -itsoffset "$delay" -i file:list -dts_delta_threshold 1000000 -i "$source" \
    -map 0:v -map 1 -map -1:V:0 -map '-1:d?' -map_metadata 1 -map_chapters 1 \
    "${named[@]}" -c copy "${others[@]}" "file:$joined" \
    -map 1:u -c copy -f null -
) || die "cannot join the segments. They stay in $parts, so repeat the command with other
options after the second --, such as -map -1:a:1 to leave out the second sound track"
matches "file:$joined" 1 "$(wc -l <"$parts/frames")" ||
  die "the joined video does not have the frames of the input, see $joined"
sync "$joined"
touch "$parts/joined"
mv "$joined" "$output"
clean
progress "done"
