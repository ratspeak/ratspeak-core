#!/usr/bin/env bash
# Checks a built Ratspeak Core for iPhone and iPad, the app and its packet
# tunnel: identifiers, versions, minimum iOS, toolchain, privacy manifests,
# bundled notices and opaque icons; for a signed build (testflight) also the
# signatures, entitlements and embedded profiles (RATSPEAK_APP_PROFILE_UUID,
# RATSPEAK_TUNNEL_PROFILE_UUID).
#   assert-ios-bundle.sh <simulator|testflight> <app-or-ipa>
set -euo pipefail

mode="${1:-}"
artifact="${2:-}"
app_id="${IOS_APP_BUNDLE_ID:-org.ratspeak.core}"
tunnel_id="${IOS_TUNNEL_BUNDLE_ID:-org.ratspeak.core.tunnel}"
group="${IOS_APP_GROUP:-group.org.ratspeak.core}"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
script_dir="$repo_root/scripts/release"
dependency_set="$repo_root/release/dependency-set.json"
set_value() { node -p "require(process.argv[1]).$1" "$dependency_set"; }
expected_version="$(set_value product.marketingVersion)"
expected_build="$(set_value product.platformBuilds.iosBundleVersion)"
expected_xcode="$(set_value toolchains.xcode)"
expected_sdk="$(set_value toolchains.iosSdk)"

if [[ "$mode" != simulator && "$mode" != testflight ]]; then
  echo "usage: assert-ios-bundle.sh <simulator|testflight> <app-or-ipa>" >&2
  exit 2
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/ratspeak-core-bundle.XXXXXX")"
trap 'rm -rf "$work"' EXIT
if [[ -d "$artifact" && "$artifact" == *.app ]]; then
  app="$artifact"
elif [[ -f "$artifact" && "$artifact" == *.ipa ]]; then
  ditto -x -k "$artifact" "$work/ipa"
  app="$work/ipa/Payload/Ratspeak Core.app"
else
  echo "expected an .app or .ipa: ${artifact:-<not supplied>}" >&2
  exit 2
fi
tunnel="$app/PlugIns/RatspeakCoreTunnel.appex"
for bundle in "$app" "$tunnel"; do
  [[ -f "$bundle/Info.plist" ]] || { echo "missing bundle: $bundle" >&2; exit 1; }
  plutil -lint "$bundle/Info.plist" >/dev/null
done

fail() { echo "$1" >&2; exit 1; }
raw() { plutil -extract "$2" raw -o - "$1" 2>/dev/null || true; }
expect() {
  local actual
  actual="$(raw "$1" "$2")"
  [[ "$actual" == "$3" ]] || fail "$1: expected $2=$3, found ${actual:-<missing>}"
}

for pair in "$app:$app_id" "$tunnel:$tunnel_id"; do
  bundle="${pair%:*}"
  info="$bundle/Info.plist"
  expect "$info" CFBundleIdentifier "${pair##*:}"
  expect "$info" CFBundleShortVersionString "$expected_version"
  expect "$info" CFBundleVersion "$expected_build"
  expect "$info" MinimumOSVersion 17.0
  expect "$info" RatspeakAppGroup "$group"
  xcode="$(raw "$info" DTXcode)"
  if [[ ! "$xcode" =~ ^[0-9]+$ ]] || ((10#$xcode / 100 != 10#${expected_xcode%%.*})); then
    fail "$info: not built with Xcode $expected_xcode: ${xcode:-<missing>}"
  fi
  sdk="$(raw "$info" DTSDKName)"
  [[ "$sdk" == "iphoneos$expected_sdk" || "$sdk" == "iphonesimulator$expected_sdk" ]] ||
    fail "$info: not built with the iOS $expected_sdk SDK: ${sdk:-<missing>}"
  bash "$script_dir/assert-ios-privacy-manifest.sh" "$bundle/PrivacyInfo.xcprivacy" >/dev/null
done
expect "$tunnel/Info.plist" NSExtension.NSExtensionPointIdentifier com.apple.networkextension.packet-tunnel
expect "$app/Info.plist" RatspeakTunnelBundle "$tunnel_id"

# The notices tauri.conf.json bundles, which ios/build-rust.sh stages.
while IFS= read -r notice; do
  [[ -s "$app/assets/$notice" ]] || fail "$app: bundled notice is missing: assets/$notice"
done < <(python3 "$script_dir/stage-bundle-resources.py" "$repo_root" ios --list)

[[ -f "$app/Assets.car" ]] || fail "$app: compiled asset catalog is missing"
xcrun --sdk iphoneos assetutil --info "$app/Assets.car" > "$work/assets.json" ||
  fail "$app: could not inspect compiled assets"
awk '
  /"AssetType" : "Icon Image"/ { in_icon = 1; icon_count++; opaque = 0; next }
  in_icon && /"Opaque" : true/ { opaque = 1 }
  in_icon && /^  }[,]?$/ { if (!opaque) bad++; in_icon = 0 }
  END { exit !(icon_count >= 4 && bad == 0) }
' "$work/assets.json" || fail "$app: compiled icon renditions are missing or not all opaque"

if [[ "$mode" == testflight ]]; then
  for pair in "$app:${RATSPEAK_APP_PROFILE_UUID:-}" "$tunnel:${RATSPEAK_TUNNEL_PROFILE_UUID:-}"; do
    bundle="${pair%:*}"
    profile_uuid="${pair##*:}"
    entitlements="$work/entitlements.plist"
    codesign --verify --strict "$bundle" || fail "$bundle: signature does not verify"
    codesign -d --entitlements - --xml "$bundle" > "$entitlements" 2>/dev/null
    expect "$entitlements" get-task-allow false
    plutil -extract 'com\.apple\.developer\.networking\.networkextension' json -o - "$entitlements" |
      grep -Fq '"packet-tunnel-provider"' || fail "$bundle: no packet tunnel entitlement"
    plutil -extract 'com\.apple\.security\.application-groups' json -o - "$entitlements" |
      grep -Fq "\"$group\"" || fail "$bundle: not in the App Group $group"
    # iCloud Keychain keeps the profile key's copy only in a group both name with the team's prefix.
    keychain="$(raw "$bundle/Info.plist" RatspeakKeychainGroup)"
    [[ "$keychain" =~ ^[A-Z0-9]{10}\.$group$ ]] || fail "$bundle: RatspeakKeychainGroup is '$keychain'"
    plutil -extract keychain-access-groups json -o - "$entitlements" |
      grep -Fq "\"$keychain\"" || fail "$bundle: not in the keychain group $keychain"
    if [[ "$bundle" == "$app" ]]; then
      # Call alerts break through a Focus; the tunnel posts them as the app's.
      expect "$entitlements" 'com\.apple\.developer\.usernotifications\.time-sensitive' true
      [[ -z "$(raw "$entitlements" 'com\.apple\.developer\.networking\.multicast')" ]] ||
        fail "$bundle: multicast belongs to the tunnel"
    else
      expect "$entitlements" 'com\.apple\.developer\.networking\.multicast' true
    fi
    [[ -n "$profile_uuid" ]] || fail "$bundle: its expected profile UUID is not set"
    security cms -D -i "$bundle/embedded.mobileprovision" -o "$work/profile.plist"
    expect "$work/profile.plist" UUID "$profile_uuid"
  done
fi

echo "Validated $mode Ratspeak Core bundle: $app"
