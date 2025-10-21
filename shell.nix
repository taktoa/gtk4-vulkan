{ pkgs ? import <nixpkgs> {} }:

pkgs.stdenv.mkDerivation {
  name = "gtk4-vulkan";

  src = null;

  buildInputs = [
    pkgs.pkg-config

    pkgs.gtk4
    pkgs.dbus
    pkgs.libepoxy

    pkgs.libclang.lib
    pkgs.mesa
    pkgs.shaderc
    pkgs.shaderc.lib
    pkgs.vulkan-loader
    pkgs.vulkan-tools-lunarg
    pkgs.vulkan-validation-layers

    pkgs.valgrind
    pkgs.renderdoc
    pkgs.gdb
  ];

  LD_LIBRARY_PATH = "${pkgs.vulkan-loader}/lib";
  VK_LAYER_PATH = "${pkgs.vulkan-validation-layers}/share/vulkan/explicit_layer.d:${pkgs.vulkan-tools-lunarg}/share/vulkan/explicit_layer.d";
  SHADERC_LIB_DIR = "${pkgs.shaderc.lib}/lib";
  LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
}
