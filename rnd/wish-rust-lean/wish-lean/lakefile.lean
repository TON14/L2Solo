import Lake
open Lake DSL

-- Point `AENEAS_LEAN_DIR` to the unpacked Aeneas Lean backend (e.g. `~/.local/opt/aeneas-toolchain/aeneas/backends/lean`).
private def aeneasLeanDir : System.FilePath :=
  match run_io (IO.getEnv "AENEAS_LEAN_DIR") with
  | some dir => dir
  | none =>
    match run_io (IO.getEnv "HOME") with
    | some home => s!"{home}/.local/opt/aeneas-toolchain/aeneas/backends/lean"
    | none => ".aeneas-lean"

require aeneas from aeneasLeanDir

package «wish-lean» where

@[default_target]
lean_lib «WishLean» where
