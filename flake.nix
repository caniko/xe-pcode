{
  description = "xe-pcode — Intel Arc GPU PCODE mailbox probe (Rust kernel module)";

  inputs.RustKernelix = {
    url = "git+ssh://git@codeberg.org/caniko/RustKernelix.git";
    # Consumer overrides: inputs.RustKernelix.follows = "RustKernelix"
  };

  outputs = {
    self,
    RustKernelix,
  }: {
    nixosModules.default = {config, ...}: let
      xePcode = RustKernelix.lib.buildRustKernelModule {
        kernel = config.boot.kernelPackages.kernel;
        src = self;
        pname = "xe-pcode";
        version = "0.1.0";
      };
    in {
      boot.extraModulePackages = [xePcode];
      boot.kernelModules = ["xe_pcode"];
    };
  };
}
