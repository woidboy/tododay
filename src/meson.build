# The app is a Cargo workspace (src/core, src/gui, src/cli); Meson runs Cargo
# and installs both binaries: `tododay` (the app) and `tododay-cli`.
cargo = find_program('cargo')
cargo_target_dir = meson.current_build_dir() / 'target'

custom_target('cargo-build',
  build_by_default: true,
  build_always_stale: true,
  console: true,
  output: ['tododay', 'tododay-cli'],
  install: true,
  install_dir: get_option('bindir'),
  command: [
    find_program('sh'), '-c',
    '"$1" build --release --locked --manifest-path "$2" --target-dir "$3" && cp "$3"/release/tododay "$3"/release/tododay-cli "$4"',
    'sh',
    cargo.full_path(),
    meson.project_source_root() / 'Cargo.toml',
    cargo_target_dir,
    meson.current_build_dir(),
  ],
)

test('cargo test', cargo,
  args: ['test', '--locked', '--manifest-path', meson.project_source_root() / 'Cargo.toml',
         '--target-dir', cargo_target_dir],
  timeout: 1200,
)
