#!/usr/bin/env bash
# Lab only. prep.sh FFMPEG WORK OUT: encoded inputs from the reference inputs D (640x368) and A (640x480, scaled to 1920x1080) and generated sound.
set -euo pipefail
F=$1 W=$2 O=$3
mkdir -p "$O"
ff() { "$F" -nostdin -v error -y "$@"; }
sd=(-stream_loop 9 -f rawvideo -pix_fmt yuv420p -s 640x368 -r 30 -i "$W/D.yuv")
hd=(-stream_loop 4 -f rawvideo -pix_fmt yuv420p -s 640x480 -r 30 -i "$W/A.yuv" -vf scale=1920:1080:flags=lanczos)
for s in sd hd; do
  declare -n in=$s
  ff "${in[@]}" -c:v libx264 -preset medium -crf 23 "$O/$s-h264.mp4"
  ff "${in[@]}" -c:v libx265 -preset fast -crf 26 -tag:v hvc1 "$O/$s-hevc.mp4"
  ff "${in[@]}" -c:v libvpx-vp9 -crf 32 -b:v 0 -cpu-used 5 -deadline good -row-mt 1 -tile-columns 2 -threads 4 "$O/$s-vp9.webm"
  ff "${in[@]}" -c:v libsvtav1 -preset 8 -crf 32 "$O/$s-av1.mp4"
done
noise=(-f lavfi -i "anoisesrc=c=pink:r=48000:a=0.3:d=10800:seed=1" -f lavfi -i "sine=f=440:r=48000:d=10800" -filter_complex "[0][1]amix=2,pan=stereo|c0=c0|c1=0.7*c0")
ff "${noise[@]}" -c:a aac -b:a 96k "$O/long-aac.mp4"
ff "${noise[@]}" -c:a libopus -b:a 64k "$O/long-opus.webm"
ff -i "$O/long-aac.mp4" -t 1200 -c copy "$O/short-aac.mp4"
ff -i "$O/long-opus.webm" -t 1200 -c copy "$O/short-opus.webm"
ff "${noise[@]}" -t 1200 -c:a flac "$O/flac.mp4"
ff "${hd[@]},noise=alls=14:allf=t" -c:v libx264 -preset veryfast -b:v 40M -g 60 /tmp/v.mp4
ff -i "$O/long-aac.mp4" -t 3600 -c copy "$O/hour-aac.mp4"
ff -stream_loop 11 -i /tmp/v.mp4 -i "$O/long-aac.mp4" -map 0:v -map 1:a -c copy -shortest "$O/big.mp4"
for f in "$O"/*; do echo "$(stat -c %s "$f") $(sha256sum < "$f" | cut -c1-16) ${f##*/}"; done | tee "$O/inputs.txt"
