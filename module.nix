{
  config,
  inputs,
  ...
}: let
  xePcode = inputs.RustKernelix.lib.buildRustKernelModule {
    kernel = config.boot.kernelPackages.kernel;
    src = ./.;
    pname = "xe-pcode";
    version = "0.1.0";
  };
in {
  boot.extraModulePackages = [xePcode];
  boot.kernelModules = ["xe_pcode"];
}
