# Encodes short videos in segments, interrupted and shared between jobs, and
# compares each frame with the source.
{ pkgs, package }:
pkgs.runCommand "compute-ffmpeg-segments-test"
  {
    nativeBuildInputs = [
      package
      pkgs.ffmpeg-headless
    ];
  }
  ''
    # The pictures of a video and nothing about their times, which containers
    # round.
    pictures() {
      ffmpeg -v error -nostdin -i "file:$1" -map 0:V:0 -fps_mode passthrough -f framemd5 - |
        grep -v '^#' | awk '{ print $NF }'
    }

    same() {
      pictures "$1" > want
      pictures "$2" > have
      test -s want
      diff -q want have
      # The sound starts as long before or after the picture, too, and goes
      # on until the same time.
      sound "$1" > want
      sound "$2" | paste want - | awk '
        function apart(a, b, most) { return a - b > most || b - a > most }
        NF != 4 || apart($1, $3, 0.05) || apart($2, $4, 0.1) ||
          ($2 == "silent") != ($4 == "silent") { print; exit 1 }
      '
    }

    # How long the sound starts before the picture, and when its last packet
    # follows the first picture.
    sound() {
      ffprobe -v error -show_entries packet=codec_type,pts_time,flags -of csv=p=0 "file:$1" |
        awk -F, '
          $3 ~ /D/ { next }
          !($1 in start) || $2 < start[$1] { start[$1] = $2 }
          !($1 in last) || $2 > last[$1] { last[$1] = $2 }
          END {
            print start["video"] - start["audio"],
              "audio" in last ? last["audio"] - start["video"] : "silent"
          }
        '
    }

    # errexit does not notice a command after ! that succeeds.
    refuse() {
      if "$@"; then
        echo "this should have failed: $*"
        exit 1
      fi
    }

    length=20
    make() {
      ffmpeg -v error -nostdin -f lavfi -i testsrc2=size=160x120:rate=30000/1001:duration=$length \
        -f lavfi -i sine=duration=$length "$@"
    }

    # Without loss, so that pictures can be compared.
    options=(-c:v ffv1)

    echo "every frame is there once, however the source is laid out"
    # B-frames across key frames, key frames further apart than the segments,
    # a container without an index, and a rotated picture whose first frames
    # an edit list hides.
    make -c:v mpeg2video -bf 2 -g 15 -c:a aac input.ts
    make -c:v libx264 -preset veryfast -g 250 -c:a aac "far apart?.ts"
    make -c:v libx264 -preset veryfast -c:a aac "#1.flv"
    make -vf "select=mod(n\,7)" -fps_mode vfr -c:v libx264 -c:a aac "file:-uneven: 1.mkv"
    make -c:v libx264 -preset veryfast -c:a aac whole.mp4
    ffmpeg -v error -nostdin -display_rotation 90 -ss 1.37 -i whole.mp4 -an -c copy \
      portrait.mp4
    ffmpeg -v error -nostdin -itsoffset 1.5 -i whole.mp4 -i whole.mp4 -map 0:v -map 1:a -c copy \
      late.mp4
    ffmpeg -v error -nostdin -i whole.mp4 -itsoffset 1.5 -i whole.mp4 -map 0:v -map 1:a -c copy \
      early.ts
    # Cuts between a key frame and the frames before it that are stored after
    # it, where a seek finds the key frame.
    make -r 25 -c:v libx264 -preset veryfast -x264-params \
      open-gop=1:keyint=76:scenecut=0:bframes=5:b-adapt=0 -c:a aac open.mp4
    make -vf setparams=color_trc=smpte2084:color_primaries=bt2020:colorspace=bt2020nc \
      -c:v ffv1 -c:a aac hdr.mkv
    for source in *.ts *.flv *.mkv *.mp4; do
      ffmpeg-segments --every 3 "$source" "$source.mkv" "''${options[@]}"
      same "$source" "$source.mkv"
      test ! -e "$source.mkv.parts"
    done
    ffprobe -v error -show_entries stream=color_transfer,color_primaries,color_space \
      -of csv=p=0 hdr.mkv.mkv | grep "bt2020nc,smpte2084,bt2020"

    echo "names, subtitles and fonts stay"
    printf '1\n00:00:01,000 --> 00:00:02,000\nhello\n' > words.srt
    ffmpeg -v error -nostdin -i whole.mp4 -i words.srt -map 0 -map 1 -c copy \
      -metadata:s:v language=jpn -metadata:s:a language=deu -metadata:s:s language=fra \
      -attach words.srt -metadata:s:t mimetype=font/ttf -metadata:s:t filename=font.ttf named.mkv
    ffmpeg-segments --every 5 named.mkv kept.mkv "''${options[@]}"
    same named.mkv kept.mkv
    ffprobe -v error -show_entries stream=codec_type:stream_tags=language,filename \
      -of csv=p=0 kept.mkv > names
    diff names - <<< "video,jpn
    audio,deu
    subtitle,fra
    attachment,font.ttf"

    echo "a sound track that is left out does not move the others"
    ffmpeg -v error -nostdin -itsoffset 2 -i whole.mp4 -i whole.mp4 -map 0 -map 1:a -c copy \
      tracks.ts
    ffmpeg-segments --every 5 tracks.ts tracks.mkv "''${options[@]}" -- -map -1:a:1
    same whole.mp4 tracks.mkv
    # Nor does one that ffmpeg makes nothing of.
    ffmpeg -v error -nostdin -i tracks.ts -map 0 -c copy -c:a:1 mp2 mp2.ts
    ffmpeg -v error -nostdin -i mp2.ts -map 0 -c copy -bsf:a:1 noise=amount=1 unknown.ts
    refuse ffmpeg-segments --every 5 unknown.ts unknown.mkv "''${options[@]}" 2> error
    grep "cannot join" error
    ffmpeg-segments --every 5 unknown.ts unknown.mkv "''${options[@]}" -- -map -1:a:1
    same whole.mp4 unknown.mkv

    # Matroska counts otherwise: a subtitle long before all else does not matter.
    ffmpeg -v error -nostdin -itsoffset 3 -i whole.mp4 -itsoffset 4.5 -i whole.mp4 -i words.srt \
      -map 0:v -map 1:a -map 2 -c copy subtitled.mkv
    ffmpeg-segments --every 5 subtitled.mkv subtitled.mp4 "''${options[@]}" -- -sn
    same subtitled.mkv subtitled.mp4

    echo "rounded times do not add up"
    length=60 make -vf "settb=1/90000,setpts=N*3003+mod(N*N*37\,331)" -fps_mode passthrough \
      -enc_time_base 1:90000 -video_track_timescale 90000 -c:v libx264 -bf 0 -c:a aac shaky.mp4
    ffmpeg-segments --every 1 shaky.mp4 shaky.mkv "''${options[@]}"
    same shaky.mp4 shaky.mkv

    echo "a segment of one or two frames keeps its place"
    # B-frames without loss, whose decoding times such a short one never tells.
    make -r 25 -t 10.08 -c:v libx264 -preset veryfast -c:a aac tail.mp4
    make -frames:v 1 -c:v mpeg4 -c:a aac still.mp4
    for source in tail.mp4 still.mp4; do
      for kind in mkv mp4; do
        ffmpeg-segments --every 5 "$source" "short.$kind" -c:v libx264 -qp 0 -bf 3
        same "$source" "short.$kind"
        rm "short.$kind"
      done
    done

    echo "a repeated command goes on after the last complete segment"
    export COMPUTE_PROGRESS=$PWD/progress
    COMPUTE_ARRAY_INDEX=0 ffmpeg-segments --every 5 --of 2 input.ts out.mkv "''${options[@]}"
    test ! -e out.mkv
    test "$(cd out.mkv.parts && echo *.segment)" = "00000.segment 00002.segment"
    cp -r out.mkv.parts half
    echo "cut short" > out.mkv.parts/00001.part
    truncate -s 100K out.mkv.parts/00002.segment
    rm progress
    ffmpeg-segments --every 5 input.ts out.mkv "''${options[@]}"
    diff progress - <<< "copying the video
    segment 2 of 4
    segment 3 of 4
    segment 4 of 4
    joining 4 segments
    done"
    same input.ts out.mkv
    ffprobe -v error -show_entries stream=codec_name -of csv=p=0 out.mkv > codecs
    diff codecs - <<< "ffv1
    aac"
    ffmpeg-segments --every 5 input.ts out.mkv "''${options[@]}" | grep "exists already"

    echo "segments of another input or other options are not used"
    mkdir other.mkv.parts
    cp half/* other.mkv.parts
    refuse ffmpeg-segments --every 5 input.ts other.mkv -c:v libx264 2> error
    grep "other options" error
    make -vf negate -c:v mpeg2video -bf 2 -g 15 -c:a aac negative.ts
    refuse ffmpeg-segments --every 5 negative.ts other.mkv "''${options[@]}" 2> error
    grep "another input" error
    rm other.mkv.parts/plan
    refuse ffmpeg-segments --every 5 negative.ts other.mkv "''${options[@]}" 2> error
    grep "no plan" error
    cmp half/00000.segment other.mkv.parts/00000.segment

    echo "jobs of an array share the work"
    export COMPUTE_ARRAY_INDEX=1
    ffmpeg-segments --every 5 --of 2 input.ts shared.mkv "''${options[@]}"
    unset COMPUTE_ARRAY_INDEX
    cp -n half/* shared.mkv.parts/
    echo mine > shared.mkv.parts/notes
    ffmpeg-segments --every 5 input.ts shared.mkv "''${options[@]}" -- -c:a libopus
    same input.ts shared.mkv
    ffprobe -v error -show_entries stream=codec_name -of csv=p=0 shared.mkv | grep -x opus
    test "$(ls shared.mkv.parts)" = notes

    echo "options without a video codec are refused, however that is spelled"
    refuse ffmpeg-segments input.ts none.mkv -b:v 1M -- -c:v ffv1 2> error
    grep "name a video codec" error
    refuse ffmpeg-segments input.ts none.mkv -c:a aac 2> error
    grep "name a video codec" error
    test ! -e none.mkv.parts
    for option in -c -codec -vcodec -c:v -codec:V -c:0 -c:v:0; do
      ffmpeg-segments input.ts spelled.mkv "$option" ffv1
      ffprobe -v error -select_streams v -show_entries stream=codec_name \
        -of csv=p=0 spelled.mkv | grep -x ffv1
      rm spelled.mkv
    done

    echo "options that lose frames are refused"
    refuse ffmpeg-segments input.ts slow.mkv "''${options[@]}" -vf fps=10 2> error
    grep "keep each at its time" error
    test ! -e slow.mkv

    echo "times that jump are refused"
    make -output_ts_offset 500 -c:v mpeg2video -c:a aac second.ts
    cat input.ts second.ts > jump.ts
    refuse ffmpeg-segments jump.ts jump.mkv "''${options[@]}" 2> error
    grep "jump, as in" error

    echo "a picture that changes its size is refused"
    for size in 160x120 320x240; do
      make -vf "scale=size=$size" -c:v libx264 -preset veryfast -c:a aac "size-$size.ts"
      echo "file 'size-$size.ts'" >> list
    done
    ffmpeg -v error -nostdin -f concat -safe 0 -i list -c copy both.ts
    refuse ffmpeg-segments --every 5 both.ts both.mkv "''${options[@]}" 2> error
    grep "changes from 160,120" error
    test ! -e both.mkv
    mkdir "$out"
  ''
