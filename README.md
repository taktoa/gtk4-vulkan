# `gtk4-vulkan`

This crate provides a GTK4 widget for drawing with Vulkan. Under the hood, it
uses a GTK4 GLArea which renders a texture, and that texture image is shared
with Vulkan using `GL_EXT_memory_object{,_fd}`. Vulkan and OpenGL are then
synchronized with `GL_EXT_semaphore{,_fd}`. The widget makes fairly minimal
assumptions about the way you are going to use Vulkan, but it is probably not
maximally general (for example, it assumes `Format::R8G8B8A8_UNORM` for the
texture image).

It has not been tested on any platform other than Linux. Patches welcome.

I encourage contributions but I don't really want to maintain this library to a
standard where others can rely on it, so I won't be uploading this to Crates.
If you want to take on the maintainer role for this library and have relevant
experience, feel free to contact me and I'd be happy to hand over ownership.

## Building

Here's the recipe I use.

First, install Nix and direnv. Then do `direnv allow .` so that you will have
the required dependencies available.

Finally, `cargo run -p gtk4-vulkan --example simple` will build and run the
`simple` example. I recommend using `rustup` so that you can work under the
`rust-toolchain.toml` pin.

As an alternative, on most Linux systems it will likely be sufficient to install
`pkg-config`, `gtk4`, `vulkan`, etc. through your distro package manager and
then run it as above. You can use `shell.nix` as a guide to the relevant
packages to install.

## Contributing

Please make sure your contributions are clean:
- `cargo fmt`
- `cargo clippy --all-targets -- -D clippy::all`
