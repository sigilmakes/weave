Start the command with `h = bash(cmd)`; in a later `python_repl` call, collect `r = await h` (this returns instantly if the command already finished) and use `r.output` and `r.exit_code`.
