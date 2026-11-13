# Dot-source this to get the portable toolchain:  . .\env.ps1
$root = $env:TOOLS_ROOT   # folder that holds tools\rust (and tools\mingw64)
$env:RUSTUP_HOME = "$root\tools\rust\rustup"
$env:CARGO_HOME  = "$root\tools\rust\cargo"
# mingw64 goes LAST: only windres is used from it; linking uses Rust's self-contained MinGW.
$env:PATH = "$root\tools\rust\cargo\bin;" + $env:PATH + ";$root\tools\mingw64\bin"
$env:TEMP = "$root\temp"; $env:TMP = "$root\temp"
