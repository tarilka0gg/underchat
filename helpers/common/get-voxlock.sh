#!/bin/sh
# Fetches, once, what "only my voice" in calls needs: VoxLock's model
# (Apache-2.0, github.com/arbazsiddiqui/voxlock, about 75 MB) and ONNX Runtime
# (MIT). Prints the folder: include/ and voxlock/ (goes beside the helpers).
set -eu
dir=${UC_VOXLOCK_DIR:-$HOME/.cache/underchat-build/voxlock-1.3}
get() { # url file sha256
    curl -fsSL --retry 3 -o "$2.part" "$1"
    echo "$3  $2.part" | sha256sum -c - >/dev/null || { echo "$2: not the expected file" >&2; exit 1; }
    mv "$2.part" "$2"
}
if [ ! -f "$dir/done" ]; then
    mkdir -p "$dir/voxlock"
    get https://github.com/microsoft/onnxruntime/releases/download/v1.32.0/onnxruntime-linux-x64-1.32.0.tgz "$dir/ort.tgz" bb169b7e374731730d2ae406fb39de7be4b315f413a9132efe896261c31bb503
    tar xzf "$dir/ort.tgz" -C "$dir" --strip-components=1
    cp -L "$dir/lib/libonnxruntime.so" "$dir/voxlock/libonnxruntime.so"
    hf=https://huggingface.co/arbazsiddiqui/voxlock/resolve/2413b292bc2c337bfc19a9802aaf3e011e68e9c4/onnx/v2
    get "$hf/enroll.onnx" "$dir/voxlock/enroll.onnx" 81f305c9b7a32f13d1401f53bb4c6301826a607c9e807e60912f36ef1b9fae29
    get "$hf/chunk_int8.onnx" "$dir/voxlock/chunk_int8.onnx" c50ffdc8d723fd4f91cb08889f3d0143491f95967b705f35c444a0b4afe88172
    touch "$dir/done"
fi
# its licence and credits, for a release
if [ ! -f "$dir/voxlock-NOTICE" ]; then
    hf=https://huggingface.co/arbazsiddiqui/voxlock/resolve/1df3074af3359070ec1c08d9627f3a28d711b9b9
    get "$hf/LICENSE" "$dir/voxlock-LICENSE" cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30
    get "$hf/NOTICE" "$dir/voxlock-NOTICE" 96b226fb45056e9a3699330a3a79cfdfc8383857e504d8920495581be69d6d0e
fi
echo "$dir"
