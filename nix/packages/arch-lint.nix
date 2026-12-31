{ lib, fetchFromGitHub, naersk }:
naersk.buildPackage {
  pname = "arch-lint";
  version = "0.11.0";
  src = fetchFromGitHub {
    owner = "ynishi";
    repo = "arch-lint";
    rev = "5023cf0a463c33fcd4fac0328847b349ee765b2b";
    hash = "sha256-qpktpL2WInzweUFSWFwJMhe1e0W1av9N0pZ9qnoUsA0=";
  };
  cargoBuildOptions = opts: opts ++ [ "-p" "arch-lint-cli" ];
  meta = {
    description = "Architecture lint tool for enforcing module boundaries";
    homepage = "https://github.com/ynishi/arch-lint";
    license = lib.licenses.asl20;
    mainProgram = "arch-lint";
  };
}
