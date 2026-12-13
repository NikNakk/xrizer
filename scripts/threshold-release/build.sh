#!/bin/bash
# Build into a private prefix only. Nothing here installs a service or a Wine prefix.
set -euo pipefail
: "${COMPONENT:?}" "${PLATFORM:?}" "${VERSION:?}" "${PREFIX:?}"
root=$PWD
work="$root/.threshold-build"
mkdir -p "$work" "$PREFIX/bin" "$PREFIX/lib" "$PREFIX/licenses"
for license in LICENSE LICENSE.* COPYING COPYING.* NOTICE NOTICE.*; do
  if [[ -f "$license" ]]; then cp "$license" "$PREFIX/licenses/"; fi
done
# Mesa keeps its licence texts in licenses/ (REUSE layout) and docs/license.rst.
if [[ -d licenses ]]; then cp -R licenses/. "$PREFIX/licenses/"; fi
if [[ -f docs/license.rst ]]; then cp docs/license.rst "$PREFIX/licenses/"; fi
if [[ "$PLATFORM" == macos-arm64 ]]; then expected_arch=arm64; else expected_arch=x86_64; fi
# DXMT's arm64 half cross-builds on an Intel runner while GitHub's arm64 macOS runners
# rarely pick up jobs. Drop this exception with the runner change in forks.json.
if [[ "$COMPONENT" == dxmt && "$PLATFORM" == macos-arm64 ]]; then expected_arch=x86_64; fi
# KosmicKrisp's x86_64 driver cross-builds on arm64: Homebrew has no Intel bottles of the
# LLVM it needs at build time, and the driver needs the macOS 26 SDK's Metal 4 headers.
if [[ "$COMPONENT" == kosmickrisp && "$PLATFORM" == macos-x86_64 ]]; then expected_arch=arm64; fi
[[ "$(uname -m)" == "$expected_arch" ]] || { echo "Wrong runner architecture" >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET=14.0
if [[ "$(uname -s)" == Darwin ]]; then
  brew install cmake ninja pkgconf
elif [[ "$COMPONENT" == xrizer && "$PLATFORM" == windows-x86_64 ]]; then
  sudo apt-get update
  sudo apt-get install --no-install-recommends -y cmake ninja-build pkg-config mingw-w64 glslc clang libclang-dev
else
  echo "Unsupported build host" >&2; exit 2
fi
clone_input() {
  local url=$1 ref=$2 destination=$3
  git init "$destination"
  git -C "$destination" remote add origin "$url"
  git -C "$destination" fetch --depth 1 origin "$ref"
  git -C "$destination" checkout --detach FETCH_HEAD
  printf '%s %s\n' "$url" "$(git -C "$destination" rev-parse HEAD)" >> "$PREFIX/build-inputs.txt"
}
# The shared foveation library (v0.6.0: process profile sharing, API level 6) that
# Monado's angular profiles, DXMT's rate maps and KosmicKrisp's implicit foveation link.
# An arm64 link-only stub of a Wine Unix library, made from an x86_64 build's exports and
# carrying the same install name. FEX runners' arm64 modules link against these; the
# runner's own aarch64-unix libraries satisfy the bindings at load. Never packaged.
link_stub() {
  python3 -I - "$1" "$2" <<'PY'
import pathlib, re, subprocess, sys, tempfile
source, output = sys.argv[1], pathlib.Path(sys.argv[2])
kinds = {}
for line in subprocess.check_output(['nm', '-gU', source], text=True).splitlines():
    fields = line.split()
    if len(fields) == 3:
        kinds[fields[2]] = fields[1]
if not kinds:
    sys.exit('no exports in ' + source)
lines = ['.text', '.p2align 2']
for name, kind in kinds.items():
    if not re.fullmatch(r'_[A-Za-z_][A-Za-z0-9_$.]*', name):
        sys.exit('unexpected export ' + name)
    if kind not in 'DSB':
        lines += [f'.globl "{name}"', f'"{name}":', '  ret']
lines += ['.data', '.p2align 3']
for name, kind in kinds.items():
    if kind in 'DSB':
        lines += [f'.globl "{name}"', f'"{name}":', '  .quad 0']
output.parent.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory() as temporary:
    assembly = pathlib.Path(temporary) / 'stub.s'
    assembly.write_text('\n'.join(lines) + '\n')
    subprocess.run(['clang', '-arch', 'arm64', '-dynamiclib', '-o', str(output), str(assembly),
                    '-Wl,-install_name,@rpath/' + output.name], check=True)
PY
}

# It installs outside the source tree: Meson rejects absolute include paths inside it.
build_threshold_foveation() {
  tf=$(mktemp -d "${RUNNER_TEMP:-/tmp}/threshold-foveation.XXXXXX")
  clone_input https://github.com/NikNakk/threshold-foveation.git 7265ebc54f754253f99fff6daf869dedebefdd8e "$work/threshold-foveation"
  cmake -S "$work/threshold-foveation" -B "$work/threshold-foveation-build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$tf" -DBUILD_TESTING=OFF \
    ${FOVEATION_ARCHITECTURES:+-DCMAKE_OSX_ARCHITECTURES="$FOVEATION_ARCHITECTURES"}
  cmake --build "$work/threshold-foveation-build" --parallel 3
  cmake --install "$work/threshold-foveation-build"
  test -f "$tf/lib/libthreshold_foveation.1.dylib"
  mkdir -p "$PREFIX/licenses/threshold-foveation"
  cp "$work/threshold-foveation/LICENSE.MIT" "$work/threshold-foveation/COPYING.LIB" "$work/threshold-foveation/NOTICE" \
    "$PREFIX/licenses/threshold-foveation/"
}
case "$COMPONENT" in
threshold-runtime)
  brew install vulkan-headers
  bash release/build-native-hosts.sh
  ;;
monado)
  brew install eigen glslang jpeg-turbo libusb molten-vk vulkan-headers vulkan-loader
  build_tag=$(git describe --tags --always --exclude 'threshold-*')
  build_threshold_foveation
  opts=(-DCMAKE_PREFIX_PATH="$tf" -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$PREFIX" -DCMAKE_INSTALL_RPATH='@loader_path/../lib'
    -DBUILD_TESTING=OFF -DGIT_DESC="$build_tag" -DXRT_FEATURE_SERVICE=ON
    -DXRT_HAVE_OPENGLES=OFF -DXRT_HAVE_SDL2=OFF -DXRT_MODULE_MONADO_GUI=OFF
    -DXRT_FEATURE_WINDOW_PEEK=OFF -DXRT_FEATURE_DEBUG_GUI=OFF -DXRT_FEATURE_CLIENT_DEBUG_GUI=OFF
    -DXRT_BUILD_DRIVER_PSSENSE=OFF -DXRT_FEATURE_OPENXR_INTERACTION_KHR_GENERIC=ON
    # Foveation extensions default off in Monado. The bridge and KosmicKrisp take the
    # rate maps and eye-tracked profiles from them.
    -DXRT_FEATURE_OPENXR_FB_SWAPCHAIN_UPDATE_STATE=ON -DXRT_FEATURE_OPENXR_FB_FOVEATION=ON
    -DXRT_FEATURE_OPENXR_FB_FOVEATION_CONFIGURATION=ON -DXRT_FEATURE_OPENXR_META_FOVEATION_EYE_TRACKED=ON
    -DXRT_FEATURE_OPENXR_MNDX_FOVEATION_METAL=ON)
  if [[ "$PLATFORM" == macos-x86_64 ]]; then
    opts+=(-DXRT_BUILD_DRIVER_PSVR2=OFF -DXRT_HAVE_LIBUSB=OFF -DXRT_HAVE_HIDAPI=OFF
      -DXRT_BUILD_DRIVER_HANDTRACKING=OFF -DXRT_FEATURE_OPENVR=OFF -DXRT_HAVE_OPENCV=OFF)
  else
    opts+=(-DXRT_BUILD_DRIVER_PSVR2=ON)
  fi
  cmake -S . -B "$work/build" -G Ninja "${opts[@]}" | tee "$work/configure.log"
  grep -q 'Angular foveation profiles: threshold-foveation' "$work/configure.log"
  if [[ "$PLATFORM" == macos-x86_64 ]]; then
    cmake --build "$work/build" --target openxr_monado --parallel 3
    cp "$work/build/src/xrt/targets/openxr/libopenxr_monado.dylib" "$PREFIX/lib/"
    mkdir -p "$PREFIX/share/openxr/1"
    printf '%s\n' '{"file_format_version":"1.0.0","runtime":{"name":"Monado","library_path":"../../../lib/libopenxr_monado.dylib"}}' > "$PREFIX/share/openxr/1/openxr_monado.json"
  else
    cmake --build "$work/build" --parallel 3
    cmake --install "$work/build"
    test -x "$PREFIX/bin/monado-service"
    test -x "$PREFIX/bin/monado-service-xpc-control"
  fi
  test -f "$PREFIX/lib/libopenxr_monado.dylib"
  # The installed service and runtime find it through their @loader_path/../lib rpath.
  cp "$tf/lib/libthreshold_foveation.1.dylib" "$PREFIX/lib/"
  # Supply the client loaders as runtime files, independent of developer prefixes.
  clone_input https://github.com/KhronosGroup/OpenXR-SDK.git f2448a8797c85814aa892efc1ab8707900fbcc78 "$work/OpenXR-SDK"
  cmake -S "$work/OpenXR-SDK" -B "$work/openxr-build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DBUILD_LOADER=ON -DDYNAMIC_LOADER=ON -DBUILD_API_LAYERS=OFF -DBUILD_TESTS=OFF
  cmake --build "$work/openxr-build" --target openxr_loader --parallel 3
  cp "$work/openxr-build/src/loader/libopenxr_loader.dylib" "$PREFIX/lib/"
  cp "$(brew --prefix vulkan-loader)/lib/libvulkan.1.dylib" "$PREFIX/lib/"

  printf '%s' "$build_tag" > "$work/build-tag"
  ;;
xrizer)
  rustup update stable --no-self-update
  rustup override set stable
  if [[ "$(uname -s)" == Darwin ]]; then
    brew install shaderc vulkan-headers vulkan-loader molten-vk
  fi
  export XRIZER_VERSION="$VERSION"
  if [[ "$PLATFORM" == windows-x86_64 ]]; then
    if [[ "$(uname -s)" == Darwin ]]; then brew install mingw-w64; fi
    rustup target add x86_64-pc-windows-gnu
    cargo xbuild --locked --release --target x86_64-pc-windows-gnu --no-default-features
    cp target/x86_64-pc-windows-gnu/release/openvr_api.dll "$PREFIX/"
    cp target/x86_64-pc-windows-gnu/release/bin/vrclient_x64.dll "$PREFIX/bin/"
    rustup target add i686-pc-windows-gnu
    cargo xbuild --locked --release --target i686-pc-windows-gnu --no-default-features
    cp target/i686-pc-windows-gnu/release/bin/vrclient.dll "$PREFIX/bin/"
    file "$PREFIX/bin/vrclient.dll" | grep 'PE32 executable'
  else
    cargo xbuild --locked --release
    cp target/release/libxrizer.dylib "$PREFIX/"
    mkdir -p "$PREFIX/bin/osx32"
    ln -s ../../libxrizer.dylib "$PREFIX/bin/osx32/vrclient.dylib"
  fi
  test -f xrizer.vrdrivermanifest && cp xrizer.vrdrivermanifest "$PREFIX/" || true
  ;;
kosmickrisp)
  if [[ "$PLATFORM" == windows-x86_64 ]]; then
    # Windows Mesa with Zink (opengl32.dll and libgallium_wgl.dll), from the same source:
    # Wine games' OpenGL renders through Zink on KosmicKrisp. The branch adds
    # wglExportMetalTextureMWXR, which xrizer uses to hand OpenGL eye textures to D3D11.
    brew install meson bison flex mingw-w64
    python3 -m venv "$work/venv"
    "$work/venv/bin/pip" install mako pyyaml packaging
    export PATH="$work/venv/bin:$(brew --prefix bison)/bin:$(brew --prefix flex)/bin:$PATH"
    printf '%s\n' '[binaries]' "c = 'x86_64-w64-mingw32-gcc'" "cpp = 'x86_64-w64-mingw32-g++'" \
      "ar = 'x86_64-w64-mingw32-ar'" "strip = 'x86_64-w64-mingw32-strip'" "windres = 'x86_64-w64-mingw32-windres'" \
      "pkg-config = 'false'" '[host_machine]' "system = 'windows'" "cpu_family = 'x86_64'" "cpu = 'x86_64'" \
      "endian = 'little'" > "$work/mingw-x86_64.ini"
    meson setup "$work/wgl-build" "$root" --cross-file "$work/mingw-x86_64.ini" \
      -Dbuildtype=release -Dwrap_mode=nodownload -Dplatforms=windows -Dgallium-drivers=zink \
      -Dvulkan-drivers= -Dopengl=true -Degl=disabled -Dgles1=disabled -Dgles2=disabled \
      -Dllvm=disabled -Dzstd=disabled -Dzlib=disabled -Dshader-cache=disabled -Dexpat=disabled \
      -Dxmlconfig=disabled -Dspirv-tools=disabled -Dmicrosoft-clc=disabled -Dvalgrind=disabled \
      -Dlibunwind=disabled -Dbuild-tests=false
    meson compile -C "$work/wgl-build"
    mkdir -p "$PREFIX/opengl"
    for name in opengl32.dll libgallium_wgl.dll; do
      built=$(find "$work/wgl-build/src" -name "$name" -print -quit)
      [[ -n "$built" ]] || { echo "Missing $name" >&2; exit 1; }
      cp "$built" "$PREFIX/opengl/"
    done
    # The Mesa DLLs link MinGW's thread library, which ships beside them.
    winpthread=$(find "$(brew --prefix mingw-w64)/" -path '*x86_64-w64-mingw32/bin/libwinpthread-1.dll' -print -quit)
    [[ -n "$winpthread" ]] || { echo "Missing libwinpthread-1.dll" >&2; exit 1; }
    cp "$winpthread" "$PREFIX/opengl/"
    mkdir -p "$PREFIX/licenses/mingw-w64"
    cp "$(brew --prefix mingw-w64)/COPYING" "$(brew --prefix mingw-w64)/AUTHORS" "$PREFIX/licenses/mingw-w64/"
    # Served through wglGetProcAddress, so it is a string in the DLL rather than an export.
    grep -q -a wglExportMetalTextureMWXR "$PREFIX/opengl/libgallium_wgl.dll" \
      || { echo "libgallium_wgl.dll lacks wglExportMetalTextureMWXR" >&2; exit 1; }
    printf 'mingw-w64 %s\n' "$(brew list --versions mingw-w64)" >> "$PREFIX/build-inputs.txt"
  else
  brew install meson bison flex molten-vk vulkan-headers vulkan-loader llvm spirv-llvm-translator spirv-tools
  python3 -m venv "$work/venv"
  "$work/venv/bin/pip" install mako pyyaml packaging
  export PKG_CONFIG_PATH="$(brew --prefix spirv-llvm-translator)/lib/pkgconfig:$(brew --prefix spirv-tools)/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
  export PATH="$(brew --prefix llvm)/bin:$work/venv/bin:$(brew --prefix bison)/bin:$(brew --prefix flex)/bin:$PATH"
  kk_options=(--buildtype release -Dplatforms=macos -Dvulkan-drivers=kosmickrisp -Dgallium-drivers=
    -Dopengl=false -Dzstd=disabled)
  if [[ "$PLATFORM" == macos-x86_64 ]]; then
    # Mesa's build-time compilers run natively; only the driver is built for x86_64, with
    # Apple's clang so that it links the SDK's zlib rather than building its own.
    meson setup "$work/host-tools" "${kk_options[@]}" -Dmesa-clc=enabled -Dprecomp-compiler=enabled
    meson compile -C "$work/host-tools" mesa_clc vtn_bindgen2 kk_clc
    export PATH="$work/host-tools/src/compiler/clc:$work/host-tools/src/compiler/spirv:$work/host-tools/src/kosmickrisp/clc:$PATH"
    FOVEATION_ARCHITECTURES=x86_64 build_threshold_foveation
    cat > "$work/cross-x86_64.ini" <<'CROSS'
[binaries]
c = ['/usr/bin/clang', '-arch', 'x86_64']
cpp = ['/usr/bin/clang++', '-arch', 'x86_64']
objc = ['/usr/bin/clang', '-arch', 'x86_64']
objcpp = ['/usr/bin/clang++', '-arch', 'x86_64']
ar = 'ar'
strip = 'strip'
pkg-config = 'pkg-config'

[properties]
pkg_config_libdir = ''
needs_exe_wrapper = true

[host_machine]
system = 'darwin'
subsystem = 'macos'
kernel = 'xnu'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
CROSS
    meson setup "$work/build" --cross-file "$work/cross-x86_64.ini" --prefix "$PREFIX" "${kk_options[@]}" \
      --prefer-static -Dllvm=disabled -Dmesa-clc=system -Dprecomp-compiler=system -Dthreshold-foveation-root="$tf"
  else
    build_threshold_foveation
    meson setup "$work/build" --prefix "$PREFIX" "${kk_options[@]}" --prefer-static -Dthreshold-foveation-root="$tf"
  fi
  meson compile -C "$work/build"
  meson install -C "$work/build"
  test -n "$(find "$PREFIX" -name '*kosmickrisp*.json' -print -quit)"
  # meson install drops the build rpath; packaging finds the library in the prefix.
  cp "$tf/lib/libthreshold_foveation.1.dylib" "$PREFIX/lib/"
  # The Khronos loader lets Wine load the driver without MoltenVK: NotProton's Vulkan
  # route for unmodified Wine puts it in a FEX runner's aarch64-unix.
  mkdir -p "$PREFIX/licenses/vulkan-loader"
  if [[ "$PLATFORM" == macos-x86_64 ]]; then
    # Homebrew's loader is arm64 only: build the same SDK release for Wine under Rosetta.
    loader_version="$(brew list --versions vulkan-headers | awk '{print $2}')"
    clone_input https://github.com/KhronosGroup/Vulkan-Loader.git "vulkan-sdk-$loader_version" "$work/vulkan-loader"
    cmake -S "$work/vulkan-loader" -B "$work/vulkan-loader-build" -G Ninja -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_OSX_ARCHITECTURES=x86_64 -DVULKAN_HEADERS_INSTALL_DIR="$(brew --prefix vulkan-headers)" \
      -DBUILD_TESTS=OFF -DCMAKE_INSTALL_PREFIX="$work/vulkan-loader-prefix"
    cmake --build "$work/vulkan-loader-build" --parallel 3
    cmake --install "$work/vulkan-loader-build"
    cp "$work/vulkan-loader-prefix/lib/libvulkan.1.dylib" "$PREFIX/lib/"
    cp "$work/vulkan-loader/LICENSE.txt" "$PREFIX/licenses/vulkan-loader/"
  else
    cp "$(brew --prefix vulkan-loader)/lib/libvulkan.1.dylib" "$PREFIX/lib/"
    cp "$(brew --prefix vulkan-loader)/LICENSE.txt" "$PREFIX/licenses/vulkan-loader/"
    printf 'vulkan-loader %s\n' "$(brew list --versions vulkan-loader)" >> "$PREFIX/build-inputs.txt"
  fi
  # The x86_64 driver serves Wine under Rosetta; only the arm64 half needs macOS Zink.
  if [[ "$PLATFORM" == macos-arm64 ]]; then
  # The release branch carries Zink's Metal interop and surfaceless fixes, so Zink
  # builds from the same source as the driver.
  # Zink builds GL, whose GLSL preprocessor needs a newer bison than macOS ships.
  export PATH="$(brew --prefix bison)/bin:$(brew --prefix flex)/bin:$PATH"
  meson setup "$work/zink-build" "$root" --buildtype release \
    -Dplatforms=macos -Dgallium-drivers=zink -Dvulkan-drivers= -Degl=enabled \
    -Dgles1=disabled -Dgles2=enabled -Dopengl=true -Dglx=disabled -Dgbm=disabled -Dllvm=disabled \
    -Dc_link_args="-Wl,-rpath,$(brew --prefix)/lib" -Dcpp_link_args="-Wl,-rpath,$(brew --prefix)/lib"
  meson compile -C "$work/zink-build"
  mkdir -p "$PREFIX/zink/src/egl" "$PREFIX/zink/src/mesa/glapi/es2api" "$PREFIX/zink/src/gallium/targets/dri"
  cp "$work/zink-build/src/egl/libEGL.dylib" "$PREFIX/zink/src/egl/"
  cp "$work/zink-build/src/mesa/glapi/es2api/libGLESv2.dylib" "$PREFIX/zink/src/mesa/glapi/es2api/"
  cp "$work/zink-build/src/gallium/targets/dri/"libgallium*.dylib "$PREFIX/zink/src/gallium/targets/dri/"
  fi
  fi
  ;;
klepton)
  make build/klepton-ld
  cp build/klepton-ld "$PREFIX/bin/"
  # The translator is the independently distributable loader. Hosts remain in threshold-runtime.
  ;;
wine)
  brew install bison mingw-w64 freetype gnutls vulkan-loader molten-vk
  export PATH="$(brew --prefix bison)/bin:$PATH"
  cd "$work"
  "$root/configure" --prefix="$PREFIX" --enable-archs=i386,x86_64 --disable-tests \
    --without-x --with-freetype --with-gnutls --without-gstreamer --without-sdl \
    --without-cups --without-sane --without-usb --without-v4l2 --without-pcap \
    --without-krb5 --without-gphoto --without-capi --without-netapi --without-opencl --without-ffmpeg
  make -j3
  make install
  # These are dlopen'd by Wine and will not appear in its Mach-O load commands.
  for lib in "$(brew --prefix gnutls)/lib/libgnutls.30.dylib" \
             "$(brew --prefix freetype)/lib/libfreetype.6.dylib" \
             "$(brew --prefix vulkan-loader)/lib/libvulkan.1.dylib" \
             "$(brew --prefix molten-vk)/lib/libMoltenVK.dylib"; do cp -L "$lib" "$PREFIX/lib/"; done
  test -x "$PREFIX/bin/wine"
  ;;
dxmt)
  # Meson rejects native LLVM includes beneath the DXMT source directory.
  work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/threshold-dxmt.XXXXXX")
  brew install meson mingw-w64
  mkdir -p "$work/wine"
  curl --fail --location --retry 3 https://github.com/3Shain/wine/releases/download/v8.16-3shain/wine.tar.gz -o "$work/wine.tar.gz"
  shasum -a 256 "$work/wine.tar.gz" >> "$PREFIX/build-inputs.txt"
  tar -xzf "$work/wine.tar.gz" -C "$work/wine"
  if [[ "$PLATFORM" == macos-arm64 ]]; then export FOVEATION_ARCHITECTURES=arm64; fi
  llvm_prefix="${THRESHOLD_LLVM_PREFIX:-$work/llvm}"
  source "$(dirname "${BASH_SOURCE[0]}")/dxmt-llvm.sh"
  build_dxmt_llvm "$llvm_prefix"
  build_threshold_foveation
  if [[ "$PLATFORM" == macos-arm64 ]]; then
    # CrossOver Preview's FEX runner runs Wine as arm64, so it loads an arm64 winemetal.so
    # from aarch64-unix. Only that Unix half is built: the cross file names an aarch64 Wine
    # host, and its PE compiler only satisfies configure. The Wine it links against is a
    # stub of the runner's aarch64-unix libraries, made from this Wine's x86_64 exports.
    stub="$work/wine-arm64"
    mkdir -p "$stub/bin" "$stub/lib/wine/aarch64-windows"
    cp "$work/wine/bin/winebuild" "$stub/bin/"
    for library in libwinecrt0.a libntdll.a libdbghelp.a; do
      cp "$work/wine/lib/wine/x86_64-windows/$library" "$stub/lib/wine/aarch64-windows/"
    done
    for library in ntdll.so winemac.so; do
      link_stub "$work/wine/lib/wine/x86_64-unix/$library" "$stub/lib/wine/aarch64-unix/$library"
    done
    printf '%s\n' '[binaries]' "c = 'x86_64-w64-mingw32-gcc'" "cpp = 'x86_64-w64-mingw32-g++'" \
      "ar = 'x86_64-w64-mingw32-ar'" "strip = 'x86_64-w64-mingw32-strip'" "windres = 'x86_64-w64-mingw32-windres'" \
      '[properties]' 'needs_exe_wrapper = true' \
      '[host_machine]' "system = 'windows'" "cpu_family = 'aarch64'" "cpu = 'aarch64'" "endian = 'little'" \
      > "$work/aarch64-unix.txt"
    meson setup "$work/build" --cross-file "$work/aarch64-unix.txt" --buildtype release \
      -Dnative_llvm_path="$llvm_prefix" -Dwine_install_path="$stub" -Dthreshold_foveation_root="$tf"
    ninja -C "$work/build" src/winemetal/unix/winemetal.so
    mkdir -p "$PREFIX/aarch64-unix"
    cp "$work/build/src/winemetal/unix/winemetal.so" "$PREFIX/aarch64-unix/"
    lipo "$PREFIX/aarch64-unix/winemetal.so" -verify_arch arm64
    lipo "$tf/lib/libthreshold_foveation.1.dylib" -verify_arch arm64
    otool -L "$PREFIX/aarch64-unix/winemetal.so" | grep -q '@rpath/libthreshold_foveation.1.dylib'
    grep -q DXMT_STAY_WARPED "$PREFIX/aarch64-unix/winemetal.so"
    cp "$tf/lib/libthreshold_foveation.1.dylib" "$PREFIX/aarch64-unix/"
    exit 0  # nothing follows the component case
  fi
  meson setup "$work/build" --cross-file build-win64.txt --buildtype release --prefix "$work/install" \
    -Dnative_llvm_path="$llvm_prefix" -Dwine_install_path="$work/wine" -Dwine_builtin_dll=true \
    -Dthreshold_foveation_root="$tf"
  meson compile -C "$work/build"
  meson install -C "$work/build"
  if [[ "$PLATFORM" == windows-x86_64 ]]; then
    cp -R "$work/install/x86_64-windows" "$PREFIX/"
    test -f "$PREFIX/x86_64-windows/d3d11.dll"
  else
    cp -R "$work/install/x86_64-unix" "$PREFIX/"
    test -f "$PREFIX/x86_64-unix/winemetal.so"
    otool -L "$PREFIX/x86_64-unix/winemetal.so" | grep -q '@rpath/libthreshold_foveation.1.dylib'
    cp "$tf/lib/libthreshold_foveation.1.dylib" "$PREFIX/x86_64-unix/"
  fi
  ;;
macos-wine-xr)
  if [[ "$PLATFORM" == windows-x86_64 ]]; then
    brew install mingw-w64
    clone_input https://github.com/KhronosGroup/OpenXR-SDK.git release-1.1.63 "$work/openxr"
    cmake -S "$work/openxr" -B "$work/loader" -G Ninja -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_SYSTEM_NAME=Windows -DCMAKE_C_COMPILER=x86_64-w64-mingw32-gcc \
      -DCMAKE_CXX_COMPILER=x86_64-w64-mingw32-g++ -DBUILD_TESTS=OFF -DBUILD_API_LAYERS=OFF \
      -DBUILD_LOADER=ON -DDYNAMIC_LOADER=ON -DBUILD_WITH_SYSTEM_JSONCPP=OFF \
      -DCMAKE_SHARED_LINKER_FLAGS='-static-libgcc -static-libstdc++'
    cmake --build "$work/loader" --target openxr_loader --parallel 3
    loader=$(find "$work/loader" -name '*openxr_loader.dll' -print -quit)
    test -n "$loader"
    cp "$loader" "$PREFIX/openxr_loader.dll"
    for license in "$work/openxr"/LICENSE*; do test ! -f "$license" || cp "$license" "$PREFIX/licenses/"; done
  else
    # No Wine/Steamworks-derived bridge is built or distributed by this recipe.
    zsh scripts/package-steam-play.zsh "$work/steam-play"
    cp -R "$work/steam-play/." "$PREFIX/"
  fi
  ;;
*) echo "Unsupported component: $COMPONENT" >&2; exit 2 ;;
esac
