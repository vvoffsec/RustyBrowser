#!/usr/bin/env bash
# Puts the finished programs into the archive that people download, and that the browser updates
# itself from. It only takes what is in a folder named `files`. Prints the name of the archive.
set -euo pipefail

built=$1
version=$(sed -n '/^version = /{s/.*"\(.*\)"/\1/p;q;}' Cargo.toml)
case $RUNNER_OS in
  Windows) system=x86_64-windows end=.exe folder=RustyBrowser programs=$folder texts=$folder ;;
  Linux) system=x86_64-linux end= folder=RustyBrowser programs=$folder texts=$folder ;;
  macOS)
    system=$(uname -m | sed s/arm64/aarch64/)-macos end=
    folder=RustyBrowser.app programs=$folder/Contents/MacOS
    # codesign takes everything beside the programs for a program.
    texts=$folder/Contents/Resources
    ;;
esac

mkdir -p "$programs/files" "$texts"
cp LICENSE "$texts"
# The license of the filter lists asks for the names of their authors.
cp lists/README.md "$texts/filter-lists.md"
cp "$built/start$end" "$programs/RustyBrowser$end"
cp "$built/rustybrowser$end" "$built/rustybrowser-vault$end" "$programs/files"
if [ "$RUNNER_OS" = Windows ]; then
  cp "$built/libEGL.dll" "$built/libGLESv2.dll" "$programs/files"
  # Not every computer has Microsoft's C++ runtime. Microsoft allows to pass these files on.
  runtime=$(ls -d "/c/Program Files/Microsoft Visual Studio"/*/*/VC/Redist/MSVC/14*/x64/Microsoft.VC*.CRT | sort -V | tail -1)
  cp "$runtime/msvcp140.dll" "$runtime/vcruntime140.dll" "$runtime/vcruntime140_1.dll" "$programs/files"
  cp "$runtime/vcruntime140.dll" "$programs"
fi
if [ "$RUNNER_OS" = macOS ]; then
  cat > "$folder/Contents/Info.plist" <<END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>RustyBrowser</string>
<key>CFBundleIdentifier</key><string>io.github.vvoffsec.RustyBrowser</string>
<key>CFBundleName</key><string>RustyBrowser</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>NSCameraUsageDescription</key><string>Websites can see you if you allow it.</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSMicrophoneUsageDescription</key><string>Websites can hear you if you allow it.</string>
</dict></plist>
END
  # Without Apple's paid account, this only says that the files belong together.
  codesign --force --sign - "$programs/files/rustybrowser"
  # With the Hardened Runtime, which the vault insists on: see vault/docs/vault.md.
  codesign --force --sign - --options runtime "$programs/files/rustybrowser-vault"
  codesign --force --sign - "$folder"
fi
archive=rustybrowser-$version-$system.tar.gz
# The oldest format, because the browser takes only plain files, and a newer one may leave out holes.
tar --format=ustar -czf "$archive" "$folder"
echo "$archive"
