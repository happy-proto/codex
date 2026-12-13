#!/bin/sh
set -eu

# 固定 Bazelisk，Bazel 本身的版本由仓库 .bazelversion 决定。
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64)
    platform=darwin-arm64
    digest=555d2ff912ccd336d0060bdb5251ef2f62629c6f8fbadb59005a45d5625793ec ;;
  Linux-x86_64)
    platform=linux-amd64
    digest=a248ae2b2b62b5baebb748f6fba7203bff1a27e5d01b55399a8406744cb539e8 ;;
  *) exit 1 ;;
esac
dir=$(mktemp -d "$RUNNER_TEMP/bazel.XXXXXX")
curl --fail --location --retry 3 "https://github.com/bazelbuild/bazelisk/releases/download/v1.30.0/bazelisk-$platform" -o "$dir/bazel"
printf '%s  %s\n' "$digest" "$dir/bazel" | shasum -a 256 -c -
chmod +x "$dir/bazel"
echo "$dir" >> "$GITHUB_PATH"
