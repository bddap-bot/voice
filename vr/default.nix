{ pkgs ? import <nixpkgs> { } }:
let
  # The model a module of the core pins.
  pinned = source: let found = builtins.match ".*const URL: &str = \"([^\"]+)\";[[:space:]]*pub const SHA256: &str = \"([0-9a-f]+)\".*" (builtins.readFile source); in pkgs.fetchurl { url = builtins.elemAt found 0; sha256 = builtins.elemAt found 1; };
  speakerModel = pinned ./core/src/speaker.rs;
  # SAVA's streaming step beside the weights it reads in place, each bf16 weight widened to the top half of an f32 as the page's `widen` does.
  turnModel = pkgs.runCommand "voice-vr-turn-model" { nativeBuildInputs = [ pkgs.python3 ]; } ''
    mkdir $out
    cp ${../docs/turn/sava.onnx} $out/sava.onnx
    python3 -c 'import struct, sys; data = open(sys.argv[1], "rb").read(); body = data[8 + struct.unpack("<Q", data[:8])[0]:]; out = bytearray(2 * len(body)); out[2::4] = body[0::2]; out[3::4] = body[1::2]; open(sys.argv[2], "wb").write(out)' ${pinned ./core/src/turn.rs} $out/sava.f32
  '';
  # The page's action embedding model at a fixed revision.
  actionModel = let
    id = builtins.elemAt (builtins.match ".*pub const MODEL: &str = \"([^\"]+)\";.*" (builtins.readFile ./core/src/action.rs)) 0;
    file = path: sha256: pkgs.fetchurl { url = "https://huggingface.co/${id}/resolve/751bff37182d3f1213fa05d7196b954e230abad9/${path}"; inherit sha256; };
  in pkgs.linkFarm "voice-vr-action-model" {
    "model_quantized.onnx" = file "onnx/model_quantized.onnx" "afdb6f1a0e45b715d0bb9b11772f032c399babd23bfc31fed1c170afc848bdb1";
    "tokenizer.json" = file "tokenizer.json" "da0e79933b9ed51798a3ae27893d3c5fa4a201126cef75586296df9b4d2c62a0";
  };
  # Real recordings of three speakers from the model authors' examples (Apache-2.0), at the capture rate and, for the turn judge, as published.
  speech = pkgs.runCommand "voice-vr-speech" { nativeBuildInputs = [ pkgs.sox ]; } (''
    mkdir $out
  '' + pkgs.lib.concatStrings (pkgs.lib.mapAttrsToList (name: { path, sha256 }: ''
    clip=${pkgs.fetchurl { url = "https://raw.githubusercontent.com/csukuangfj/sr-data/92b4978ba6b4358e95be385e51e86ece86524d33/${path}"; inherit sha256; }}
    sox $clip -r 48000 -e floating-point -b 32 -c 1 -t raw $out/${name}.f32
    sox $clip -e floating-point -b 32 -c 1 -t raw $out/${name}.16k.f32
  '') {
    leijun-sr-1 = { path = "enroll/leijun-sr-1.wav"; sha256 = "160a3d9bf5dd5038da8191b4430e1f3f751461613ae9489401b6b35a61b488ad"; };
    leijun-sr-2 = { path = "enroll/leijun-sr-2.wav"; sha256 = "37a759c036f2520d143708dfe46d45901b38a0a6e621b52d6f1aef2c000d7fe0"; };
    leijun-test-sr-1 = { path = "test/leijun-test-sr-1.wav"; sha256 = "36cda04ee4d10e38095de73b77c99e8e7c54347232967a9cde4cf54f7d496bab"; };
    leijun-test-sr-2 = { path = "test/leijun-test-sr-2.wav"; sha256 = "84b85e7413b5348303a95bd78813e4d669b4dc70fa5a99990b9860ca6fda91e8"; };
    fangjun-test-sr-1 = { path = "test/fangjun-test-sr-1.wav"; sha256 = "9175e523081bf6a630ce72a55b05f92148eaafaf58cbbbe743686cd81c50848e"; };
    speaker2_a_en = { path = "test/3d-speaker/speaker2_a_en_16k.wav"; sha256 = "a723c134978a17fe12ca2374d0281a8003a56fa44ff9d2249a08791714983362"; };
  }));
  # The scripted phoneme sequences in each American English MBROLA voice, at the rate the overlay plays speech.
  phonemes = pkgs.runCommand "voice-vr-phonemes" { nativeBuildInputs = [ pkgs.mbrola pkgs.sox ]; } ''
    mkdir $out
    for voice in us1 us2 us3; do
      for script in ${./visemes/scripted}/*.pho; do
        mbrola -e ${pkgs.mbrola}/share/mbrola/voices/$voice/$voice $script spoken.wav
        sox spoken.wav -r 48000 -e floating-point -b 32 -c 1 -t raw $out/$voice-$(basename $script .pho).f32
      done
    done
  '';
  cargoLock = {
    lockFile = ./Cargo.lock;
    outputHashes."avatar-core-0.1.0" = "sha256-9EnY7Mr0hM+9k678hYpaya9Ewhc/Bk14NTwN3tknVDk=";
  };
  # The crate with nothing of its own in it, whose compile every edit reuses.
  empty = pkgs.runCommand "source" { } ''
    mkdir -p $out/vr/src $out/vr/core/src
    cp ${./Cargo.toml} $out/vr/Cargo.toml
    cp ${./core/Cargo.toml} $out/vr/core/Cargo.toml
    cp ${./Cargo.lock} $out/vr/Cargo.lock
    echo 'fn main() {}' > $out/vr/src/main.rs
    touch $out/vr/src/page.rs $out/vr/core/src/lib.rs
  '';
  withDeps = deps: ''
    # Cargo reads a dependency newer than its dependent as rebuilt; the store's one mtime keeps copy order out of that test.
    cp -r --preserve=timestamps ${deps} target
    chmod -R u+w target
    find "$NIX_BUILD_TOP/cargo-vendor-dir" -exec touch -h -d @1 {} +
  '';
  # The page's figure and its conversation's logic: the overlay's own modules as WebAssembly.
  page = let
    common = {
      version = "0.1.0";
      cargoRoot = "vr";
      inherit cargoLock;
      nativeBuildInputs = [ pkgs.lld ];
      auditable = false;
      doCheck = false;
      buildPhase = ''
        runHook preBuild
        export CARGO_TARGET_DIR=$PWD/target
        (cd vr && cargo build -j $NIX_BUILD_CORES --offline --release --lib --target wasm32-unknown-unknown && cargo rustc -j $NIX_BUILD_CORES --offline --release -p voice-core --lib --crate-type cdylib --target wasm32-unknown-unknown -- -C strip=symbols)
        runHook postBuild
      '';
    };
    deps = pkgs.rustPlatform.buildRustPackage (common // {
      pname = "voice-page-deps";
      src = empty;
      installPhase = ''
        find target \( -name '*figure*' -o -name '*voice_core*' -o -name 'voice-core*' \) -prune -exec rm -rf {} +
        cp -r target $out
      '';
    });
  in pkgs.rustPlatform.buildRustPackage (common // {
    pname = "voice-page";
    src = pkgs.lib.fileset.toSource {
      root = ./..;
      fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./core ./src ./motions ./shaders ./visemes/weights.bin ../docs/poses/standing.json ../docs/moods.json ../docs/identity.js ];
    };
    preBuild = withDeps deps;
    installPhase = "install -Dm644 -t $out target/wasm32-unknown-unknown/release/figure.wasm && install -Dm644 target/wasm32-unknown-unknown/release/voice_core.wasm $out/core.wasm";
  });
  # The newest glibc the standalone headset's SteamOS ships; the bundle runs on the system's own loader and libraries.
  deviceGlibc = "2.39";
  host = target: let
    cross = target.stdenv.hostPlatform != pkgs.stdenv.hostPlatform;
    inherit (target.rust.envVars) ccForBuild cxxForBuild;
    build = pkgs.stdenv.buildPlatform.rust.cargoEnvVarTarget;
    common = {
      version = "0.1.0";
      cargoRoot = "vr";
      buildAndTestSubdir = "vr";
      inherit cargoLock;
      nativeBuildInputs = [ target.buildPackages.cmake target.rustPlatform.bindgenHook ] ++ pkgs.lib.optionals cross [ pkgs.cargo-zigbuild ];
      dontUseCmakeConfigure = true;
    } // pkgs.lib.optionalAttrs cross {
      # nixpkgs' glibc outruns the headset's, and a linker binds each symbol at the newest version it sees; zig links against the headset's own.
      auditable = false;
      dontCargoBuild = true;
      buildPhase = ''
        runHook preBuild
        export CARGO_ZIGBUILD_ZIG_PATH=${pkgs.zig}/bin/zig HOME=$TMPDIR ZIG_GLOBAL_CACHE_DIR=$TMPDIR/zig ZIG_LOCAL_CACHE_DIR=$TMPDIR/zig CARGO_TARGET_DIR=$PWD/target CARGO_PROFILE_RELEASE_STRIP=false
        (cd vr && env CC_${build}=${ccForBuild} CXX_${build}=${cxxForBuild} CARGO_TARGET_${build}_LINKER=${ccForBuild} HOST_CC=${ccForBuild} HOST_CXX=${cxxForBuild} cargo zigbuild -j $NIX_BUILD_CORES --target ${target.stdenv.hostPlatform.rust.rustcTarget}.${deviceGlibc} --offline --profile release)
        runHook postBuild
      '';
    };
    # Keyed on the manifest alone, so every worktree and edit reuses one compile of the crate graph per target.
    deps = target.rustPlatform.buildRustPackage (common // {
      pname = "voice-vr-deps";
      src = empty;
      dontCargoInstall = true;
      installPhase = ''
        find target \( -name 'voice-vr*' -o -name 'voice_vr*' -o -name '*figure*' -o -name '*voice_core*' -o -name 'voice-core*' \) -prune -exec rm -rf {} +
        cp -r target $out
      '';
    });
  in target.rustPlatform.buildRustPackage (common // {
    pname = "voice-vr";
    src = pkgs.lib.fileset.toSource {
      root = ./..;
      fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./core ./src ./motions ./shaders ./golden ./visemes ../docs/poses/standing.json ../docs/moods.json ../docs/identity.js ../docs/wake/melspectrogram.onnx ../docs/wake/embedding_model.onnx ../scripts/wake-demo.json ../test/fixtures/delegated-reply-capture.json ../test/fixtures/wake-phrase.json ../test/fixtures/action-sentences.json ];
    };
    preBuild = withDeps deps;
    cargoTestFlags = [ "--workspace" ];
    preCheck = ''
      export LD_LIBRARY_PATH=${pkgs.vulkan-loader}/lib
      export VK_ICD_FILENAMES=${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.${pkgs.stdenv.hostPlatform.parsed.cpu.name}.json
      export VOICE_VR_SPEAKER_MODEL=${speakerModel} VOICE_VR_SPEECH=${speech} VOICE_VR_ACTION_MODEL=${actionModel} VOICE_VR_TURN_MODEL=${turnModel} VOICE_VR_PHONEMES=${phonemes}
      export VOICE_VR_EXPORTER_FIXTURE=$NIX_BUILD_TOP/cargo-vendor-dir/avatar-core-0.1.0/fixtures/synthetic.glb
    '';
  } // pkgs.lib.optionalAttrs (!cross) {
    # lavapipe takes a descriptor set its pool has no room for; SwiftShader refuses it as the headset's driver does.
    postCheck = ''
      (cd "$NIX_BUILD_TOP/source/vr" && VK_ICD_FILENAMES=${pkgs.swiftshader}/share/vulkan/icd.d/vk_swiftshader_icd.json $(grep -l both_eyes_draw_the_textured_figure_on_a_clear_background $(find ../target -path '*/release/deps/voice_vr-*' -type f -executable)) --exact render::tests::both_eyes_draw_the_textured_figure_on_a_clear_background)
    '';
  });
  native = host pkgs;
  aarch64 = host pkgs.pkgsCross.aarch64-multiplatform;
  runtimeLibraries = pkgs.lib.makeLibraryPath [ pkgs.vulkan-loader pkgs.libglvnd pkgs.libuuid ];
  bundle = pkgs.runCommand "voice-vr-aarch64-bundle" { nativeBuildInputs = [ pkgs.patchelf pkgs.binutils pkgs.nukeReferences ]; allowedReferences = [ ]; } ''
    mkdir -p $out/bin $out/share
    install -m755 ${aarch64}/bin/voice-vr $out/bin/voice-vr-host
    install -m644 ${speakerModel} $out/share/speaker.onnx
    install -Dm644 -t $out/share/turn ${turnModel}/sava.onnx ${turnModel}/sava.f32
    install -Dm644 -t $out/share/action ${actionModel}/model_quantized.onnx ${actionModel}/tokenizer.json
    patchelf --set-interpreter /lib/ld-linux-aarch64.so.1 --remove-rpath $out/bin/voice-vr-host
    nuke-refs $out/bin/voice-vr-host

    readelf -h $out/bin/voice-vr-host | grep -q 'Machine: *AArch64'
    needed=$(readelf -d $out/bin/voice-vr-host | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | sort | tr '\n' ' ')
    for library in $needed; do
      case $library in
        libc.so.6|libm.so.6|ld-linux-aarch64.so.1) ;;
        *) echo "voice-vr-host needs $library, which the headset may lack" >&2; exit 1 ;;
      esac
    done
    newest=$(readelf -V $out/bin/voice-vr-host | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -V | tail -1)
    if [ "$(printf '%s\n' "$newest" ${deviceGlibc} | sort -V | tail -1)" != ${deviceGlibc} ]; then
      echo "voice-vr-host needs glibc $newest, newer than the headset's ${deviceGlibc}" >&2; exit 1
    fi
    grep -q linuxarm64 $out/bin/voice-vr-host

    install -m755 ${./voice-vr.sh} $out/bin/voice-vr
    timeout 120 sh ${./voice-vr-test.sh} $out/bin/voice-vr
    substitute ${./voice-vr.vrmanifest} $out/voice-vr.vrmanifest --replace-fail '"binary_path_linux": "@out@/bin/voice-vr"' '"binary_path_linux_arm": "bin/voice-vr"'
  '';
in
pkgs.runCommand "voice-vr-${native.version}" { nativeBuildInputs = [ pkgs.makeWrapper ]; passthru = rec { inherit bundle page; crates = native.cargoDeps; unchecked = native.overrideAttrs { doCheck = false; }; simulatedController = import ./simulated { inherit pkgs; }; harness = import ./harness { inherit pkgs simulatedController; }; }; } ''
  makeWrapper ${native}/bin/voice-vr $out/bin/voice-vr \
    --prefix LD_LIBRARY_PATH : ${runtimeLibraries} \
    --set-default VOICE_VR_SPEAKER_MODEL ${speakerModel} \
    --set-default VOICE_VR_ACTION_MODEL ${actionModel} \
    --set-default VOICE_VR_TURN_MODEL ${turnModel}
  mkdir -p $out/share/voice-vr
  substitute ${./voice-vr.vrmanifest} $out/share/voice-vr/voice-vr.vrmanifest --subst-var out
''
