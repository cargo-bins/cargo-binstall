#!/bin/bash
# Write a minimal macOS SDK into $1, to link the macOS release builds on Linux
# (SDKROOT for .github/scripts/macos-linker.sh). Apple's SDK may only be used
# on Macs, but the linker only needs to know which library has which symbol:
# zig (from zigbuild-requirements.txt) ships that for libSystem, and the rest
# is what our dependencies use of three frameworks and libiconv.
#
# If the link fails with "undefined symbol: _CF.." (or _Sec.., _SC..), a
# dependency uses something new: add it below.

set -euo pipefail

out="$1"
lib="$out/usr/lib"
mkdir -p "$lib"

# The SDK version is recorded in the binaries, and macOS turns some newer
# behaviour on by it.
echo '{"CanonicalName":"macosx26.0","Version":"26.0","MaximumDeploymentTarget":"26.0.99"}' > "$out/SDKSettings.json"

libc="$(python3 -c 'import os, ziglang; print(os.path.dirname(ziglang.__file__))')/lib/libc"
cp -R "$libc/include/any-darwin-any" "$out/usr/include"
cp "$libc/darwin/libSystem.tbd" "$lib"
ln -sf libSystem.tbd "$lib/libc.tbd"
ln -sf libSystem.tbd "$lib/libm.tbd"

# stub FILE INSTALL_NAME VERSION SYMBOL...
stub() {
    local file="$1" install_name="$2" version="$3"
    shift 3
    mkdir -p "$(dirname "$file")"
    cat > "$file" <<EOF
--- !tapi-tbd
tbd-version: 4
targets: [ x86_64-macos, arm64-macos ]
install-name: '$install_name'
current-version: $version
compatibility-version: $version
exports:
  - targets: [ x86_64-macos, arm64-macos ]
    symbols: [ $(printf '_%s, ' "$@")]
...
EOF
}

# framework NAME VERSION SYMBOL...
framework() {
    local path="/System/Library/Frameworks/$1.framework"
    stub "$out$path/$1.tbd" "$path/Versions/A/$1" "${@:2}"
}

stub "$lib/libiconv.tbd" /usr/lib/libiconv.2.dylib 7 iconv iconv_close iconv_open

framework CoreFoundation 150 \
    CFArrayCreate CFDataCreate CFDateCreate CFDictionaryCreate \
    CFDictionaryGetValueIfPresent CFErrorCopyDescription CFErrorGetCode \
    CFGetTypeID CFNumberGetTypeID CFNumberGetValue CFRelease CFRetain \
    CFStringCreateWithBytes CFStringGetBytes CFStringGetCStringPtr \
    CFStringGetLength CFStringGetTypeID kCFAbsoluteTimeIntervalSince1970 \
    kCFAllocatorDefault kCFBooleanFalse kCFBooleanTrue kCFTypeArrayCallBacks \
    kCFTypeDictionaryKeyCallBacks kCFTypeDictionaryValueCallBacks

framework Security 1 \
    SecCertificateCopySubjectSummary SecCertificateCreateWithData \
    SecCopyErrorMessageString SecKeychainCopyDefault \
    SecKeychainFindGenericPassword SecKeychainItemFreeContent SecPolicyCreateSSL \
    SecTrustCreateWithCertificates SecTrustEvaluateWithError \
    SecTrustSetAnchorCertificates SecTrustSetAnchorCertificatesOnly \
    SecTrustSetOCSPResponse SecTrustSetVerifyDate

framework SystemConfiguration 1 \
    SCDynamicStoreCopyProxies SCDynamicStoreCreateWithOptions \
    kSCDynamicStoreUseSessionKeys kSCPropNetProxiesHTTPEnable \
    kSCPropNetProxiesHTTPPort kSCPropNetProxiesHTTPProxy \
    kSCPropNetProxiesHTTPSEnable kSCPropNetProxiesHTTPSPort \
    kSCPropNetProxiesHTTPSProxy

# aws-lc-sys turns its CPU jitter entropy off if this header is missing, but
# uses nothing from it.
headers="$out/System/Library/Frameworks/CoreServices.framework/Headers"
mkdir -p "$headers"
: > "$headers/CoreServices.h"
