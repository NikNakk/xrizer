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
# It installs outside the source tree: Meson rejects absolute include paths inside it.
build_threshold_foveation() {
  tf=$(mktemp -d "${RUNNER_TEMP:-/tmp}/threshold-foveation.XXXXXX")
  clone_input https://github.com/NikNakk/threshold-foveation.git 7265ebc54f754253f99fff6daf869dedebefdd8e "$work/threshold-foveation"
  cmake -S "$work/threshold-foveation" -B "$work/threshold-foveation-build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$tf" -DBUILD_TESTING=OFF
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
    -DXRT_BUILD_DRIVER_PSSENSE=OFF -DXRT_FEATURE_OPENXR_INTERACTION_KHR_GENERIC=ON)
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
  else
    cargo xbuild --locked --release
    cp target/release/libxrizer.dylib "$PREFIX/"
    mkdir -p "$PREFIX/bin/osx32"
    ln -s ../../libxrizer.dylib "$PREFIX/bin/osx32/vrclient.dylib"
  fi
  test -f xrizer.vrdrivermanifest && cp xrizer.vrdrivermanifest "$PREFIX/" || true
  ;;
kosmickrisp)
  brew install meson bison flex molten-vk vulkan-headers vulkan-loader llvm spirv-llvm-translator spirv-tools
  python3 -m venv "$work/venv"
  "$work/venv/bin/pip" install mako pyyaml packaging
  export PKG_CONFIG_PATH="$(brew --prefix spirv-llvm-translator)/lib/pkgconfig:$(brew --prefix spirv-tools)/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
  export PATH="$(brew --prefix llvm)/bin:$work/venv/bin:$(brew --prefix bison)/bin:$(brew --prefix flex)/bin:$PATH"
  build_threshold_foveation
  meson setup "$work/build" --prefix "$PREFIX" --buildtype release -Dplatforms=macos \
    -Dvulkan-drivers=kosmickrisp -Dgallium-drivers= -Dopengl=false -Dzstd=disabled --prefer-static \
    -Dthreshold-foveation-root="$tf"
  meson compile -C "$work/build"
  meson install -C "$work/build"
  test -n "$(find "$PREFIX" -name '*kosmickrisp*.json' -print -quit)"
  # meson install drops the build rpath; packaging finds the library in the prefix.
  cp "$tf/lib/libthreshold_foveation.1.dylib" "$PREFIX/lib/"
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
  clone_input https://github.com/llvm/llvm-project.git llvmorg-15.0.7 "$work/llvm-source"
  cmake -S "$work/llvm-source/llvm" -B "$work/llvm-build" -G Ninja \
    -DCMAKE_INSTALL_PREFIX="$work/llvm" -DCMAKE_BUILD_TYPE=Release \
    -DLLVM_ENABLE_ASSERTIONS=ON -DLLVM_ENABLE_ZSTD=OFF -DLLVM_TARGETS_TO_BUILD= \
    -DLLVM_BUILD_TOOLS=OFF -DLLVM_INCLUDE_BENCHMARKS=OFF \
    -DCMAKE_CXX_FLAGS=-D_LIBCPP_KEEP_TRANSITIVE_INCLUDES_LLVM23
  cmake --build "$work/llvm-build" --parallel 3
  cmake --install "$work/llvm-build"
  build_threshold_foveation
  meson setup "$work/build" --cross-file build-win64.txt --buildtype release --prefix "$work/install" \
    -Dnative_llvm_path="$work/llvm" -Dwine_install_path="$work/wine" -Dwine_builtin_dll=true \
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
