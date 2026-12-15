{
  outputs = { self }:
    let
      system = "x86_64-linux";
      fail = name: spins: derivation {
        inherit name system;
        builder = "/bin/sh";
        args = [ "-c" "i=0; while [ $i -lt ${toString spins} ]; do i=$((i+1)); done; echo building ${name}; echo error: ${name} is broken >&2; exit 1" ];
      };
    in {
      checks.${system} = {
        alpha = fail "alpha-1.0" 0;
        beta = fail "beta-2.0" 2000000;
      };
    };
}
