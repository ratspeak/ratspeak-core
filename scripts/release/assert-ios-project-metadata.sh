#!/usr/bin/env bash
set -euo pipefail

repo_root="${1:-.}"
dependency_set="$repo_root/release/dependency-set.json"
expected_version="${EXPECTED_IOS_VERSION:-$(node -p "require(process.argv[1]).product.marketingVersion" "$dependency_set")}"
expected_build="${EXPECTED_IOS_BUILD:-$(node -p "require(process.argv[1]).product.platformBuilds.iosBundleVersion" "$dependency_set")}"
apple="$repo_root/src-tauri/gen/apple"
project_model="$apple/project.yml"
project_file="$apple/ratspeak-core.xcodeproj/project.pbxproj"
info_plist="$apple/ratspeak-core_iOS/Info.plist"
privacy_manifest="$apple/ratspeak-core_iOS/PrivacyInfo.xcprivacy"
entitlements="$apple/ratspeak-core_iOS/ratspeak-core_iOS.entitlements"
tunnel_plist="$apple/RatspeakCoreTunnel/Info.plist"
tunnel_privacy_manifest="$apple/RatspeakCoreTunnel/PrivacyInfo.xcprivacy"
tunnel_entitlements="$apple/RatspeakCoreTunnel/RatspeakCoreTunnel.entitlements"
expected_team_id="X92A7KF9SP"

for required_file in "$project_model" "$project_file" "$info_plist" "$privacy_manifest" "$entitlements" \
  "$tunnel_plist" "$tunnel_privacy_manifest" "$tunnel_entitlements"; do
  if [[ ! -f "$required_file" ]]; then
    echo "Required iOS project file is missing: $required_file" >&2
    exit 1
  fi
done

plist_raw() {
  plutil -extract "$2" raw -o - "$1" 2>/dev/null
}

plist_json() {
  plutil -extract "$2" json -o - "$1" 2>/dev/null
}

expect_raw() {
  local plist="$1" key="$2" expected="$3" actual
  actual="$(plist_raw "$plist" "$key" || true)"
  if [[ "$actual" != "$expected" ]]; then
    echo "$plist: expected $key=$expected, found ${actual:-<missing>}" >&2
    exit 1
  fi
}

expect_json() {
  local plist="$1" key="$2" expected="$3" actual
  actual="$(plist_json "$plist" "$key" || true)"
  if [[ "$actual" != "$expected" ]]; then
    echo "$plist: unexpected $key: ${actual:-<missing>}" >&2
    exit 1
  fi
}

for plist in "$info_plist" "$privacy_manifest" "$entitlements" "$tunnel_plist" "$tunnel_privacy_manifest" \
  "$tunnel_entitlements"; do
  plutil -lint "$plist" >/dev/null
done

for plist in "$info_plist" "$tunnel_plist"; do
  expect_raw "$plist" CFBundleIdentifier '$(PRODUCT_BUNDLE_IDENTIFIER)'
  expect_raw "$plist" CFBundleShortVersionString "$expected_version"
  expect_raw "$plist" CFBundleVersion "$expected_build"
  expect_raw "$plist" RatspeakAppGroup 'group.$(RATSPEAK_BUNDLE_ID)'
  expect_raw "$plist" RatspeakKeychainGroup '$(AppIdentifierPrefix)group.$(RATSPEAK_BUNDLE_ID)'
done
expect_raw "$info_plist" RatspeakTunnelBundle '$(RATSPEAK_BUNDLE_ID).tunnel'
expect_raw "$info_plist" LSRequiresIPhoneOS true
expect_raw "$info_plist" UILaunchStoryboardName LaunchScreen
expect_raw "$info_plist" UIApplicationSceneManifest.UIApplicationSupportsMultipleScenes false
expect_json "$info_plist" UIRequiredDeviceCapabilities '["arm64","metal"]'
expect_json "$info_plist" UISupportedInterfaceOrientations '["UIInterfaceOrientationPortrait"]'
expect_json "$info_plist" 'UISupportedInterfaceOrientations~ipad' '["UIInterfaceOrientationPortrait","UIInterfaceOrientationPortraitUpsideDown","UIInterfaceOrientationLandscapeLeft","UIInterfaceOrientationLandscapeRight"]'
expect_raw "$tunnel_plist" NSExtension.NSExtensionPointIdentifier com.apple.networkextension.packet-tunnel

for permission_key in NSBluetoothAlwaysUsageDescription NSCameraUsageDescription NSLocalNetworkUsageDescription \
  NSLocationWhenInUseUsageDescription; do
  if [[ -z "$(plist_raw "$info_plist" "$permission_key" || true)" ]]; then
    echo "$info_plist: missing or empty $permission_key" >&2
    exit 1
  fi
done
# A packet tunnel may not use the microphone, and the app runs nothing in the background itself.
for absent_key in NSMicrophoneUsageDescription UIBackgroundModes UIRequiresFullScreen; do
  if plutil -extract "$absent_key" raw -o - "$info_plist" >/dev/null 2>&1; then
    echo "$info_plist: $absent_key must not be declared" >&2
    exit 1
  fi
done

for entitlements_file in "$entitlements" "$tunnel_entitlements"; do
  expect_json "$entitlements_file" 'com\.apple\.developer\.networking\.networkextension' '["packet-tunnel-provider"]'
  expect_json "$entitlements_file" 'com\.apple\.security\.application-groups' '["group.$(RATSPEAK_BUNDLE_ID)"]'
  expect_json "$entitlements_file" keychain-access-groups \
    '["$(AppIdentifierPrefix)$(PRODUCT_BUNDLE_IDENTIFIER)","$(AppIdentifierPrefix)group.$(RATSPEAK_BUNDLE_ID)"]'
done
# Ratspeak's call alerts break through a Focus; the tunnel posts them as the app's, whose App ID holds this.
expect_raw "$entitlements" 'com\.apple\.developer\.usernotifications\.time-sensitive' true
# The host's multicast runs in the tunnel, whose App ID alone holds it.
expect_raw "$tunnel_entitlements" 'com\.apple\.developer\.networking\.multicast' true
if plutil -extract 'com\.apple\.developer\.networking\.multicast' raw -o - "$entitlements" >/dev/null 2>&1; then
  echo "$entitlements: multicast belongs to the tunnel" >&2
  exit 1
fi
# Whether Ratspeak is installed, for the hand-off cards.
expect_json "$info_plist" LSApplicationQueriesSchemes '["ratspeak","ratspeak-2"]'

for declaration in \
  'RATSPEAK_BUNDLE_ID: org.ratspeak.core' \
  'PRODUCT_BUNDLE_IDENTIFIER: $(RATSPEAK_BUNDLE_ID)' \
  'PRODUCT_BUNDLE_IDENTIFIER: $(RATSPEAK_BUNDLE_ID).tunnel' \
  "DEVELOPMENT_TEAM: $expected_team_id" \
  'iOS: 17.0' \
  'TARGETED_DEVICE_FAMILY: "1,2"' \
  'path: ratspeak-core_iOS/PrivacyInfo.xcprivacy' \
  'path: RatspeakCoreTunnel/PrivacyInfo.xcprivacy' \
  'buildPhase: resources'; do
  if ! grep -Fq "$declaration" "$project_model"; then
    echo "$project_model: missing declaration: $declaration" >&2
    exit 1
  fi
done

team_setting_count="$(grep -Ec "DEVELOPMENT_TEAM = \"?$expected_team_id\"?;" "$project_file" || true)"
all_team_setting_count="$(grep -Fc 'DEVELOPMENT_TEAM = ' "$project_file" || true)"
if [[ "$team_setting_count" -lt 2 || "$all_team_setting_count" -ne "$team_setting_count" ]]; then
  echo "$project_file: every configuration must sign with team $expected_team_id" >&2
  exit 1
fi

if [[ "$(grep -Fc 'PrivacyInfo.xcprivacy in Resources' "$project_file" || true)" -ne 4 ]]; then
  echo "$project_file: the app and the tunnel each carry a privacy manifest in Resources" >&2
  exit 1
fi

if ! grep -Fq 'RatspeakCoreTunnel.appex in Embed Foundation Extensions' "$project_file"; then
  echo "$project_file: the packet tunnel is not embedded" >&2
  exit 1
fi

# Every declaration of the build agrees: project.yml (xcodegen rewrites the plists from it) and
# tauri.conf.json (Android's versionCode, Tauri's iOS bundle version).
model_values() {
  sed -n "s/^[[:space:]]*$1:[[:space:]]*//p" "$project_model" | tr -d '"' | sort -u
}
if [[ "$(model_values CFBundleVersion)" != "$expected_build" || \
  "$(model_values CFBundleShortVersionString)" != "$expected_version" ]]; then
  echo "$project_model: every target must declare $expected_version ($expected_build)" >&2
  exit 1
fi
tauri_builds="$(node -p 'const b = require(process.argv[1]).bundle; `${b.android.versionCode} ${b.iOS.bundleVersion}`' \
  "$repo_root/src-tauri/tauri.conf.json")"
if [[ "$tauri_builds" != "$expected_build $expected_build" ]]; then
  echo "src-tauri/tauri.conf.json: Android versionCode and iOS bundleVersion must be $expected_build, found $tauri_builds" >&2
  exit 1
fi

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
bash "$script_dir/assert-ios-privacy-manifest.sh" "$privacy_manifest"
bash "$script_dir/assert-ios-privacy-manifest.sh" "$tunnel_privacy_manifest"

echo "iOS project metadata is release-consistent."
