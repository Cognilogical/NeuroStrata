namespace NeuroStrata.ShellExemption

/-- A total, deterministic model of the shell-exemption decision. The Rust
    implementation in `src/formal_kernel_shell.rs::evaluate_shell_exemption`
    (re-exported by `src/formal_kernel.rs`) is the executable source of truth;
    this Lean counterpart exists to discharge the
    totality and determinism obligations for the gate. It is a coarse token
    denylist. Rust applies the same tokens to the read-only heads
    (`has_denied_shell_token`), so `tail -f`, `grep -F` and `ls -d` stay under
    the guard in both models; the read-only heads and redirects are decided
    by `readOnlyCommandVerdict` below, and only that model feeds the
    `SHELL_READONLY` parity rows. The JSON envelope is not modeled; its
    verdicts are pinned by the shared corpus
    `tests/fixtures/shell-exemption-verdicts.json` instead. -/
def evaluateShellExemption (payload : String) : Bool :=
  !(payload.contains "force" ||
    payload.contains "--delete" ||
    payload.contains "--dele" ||
    payload.contains "--no-verify" ||
    payload.contains "-X" ||
    payload.contains "-f" ||
    payload.contains "-F" ||
    payload.contains ":refs" ||
    payload.contains " & " ||
    payload.endsWith " &" ||
    payload.contains "-d")

theorem evaluateShellExemption_total (payload : String) :
    ∃ b : Bool, evaluateShellExemption payload = b := by
  refine ⟨_, rfl⟩

theorem evaluateShellExemption_deterministic (p : String) :
    evaluateShellExemption p = evaluateShellExemption p := by
  rfl

/-- Parser resource limits are implementation-level fail-closed behaviour:
    deeply nested caller JSON cannot turn a mutating command into an exempt
    one. The Rust reader bounds recursion at 64 levels and returns no verdict
    for shapes it cannot fully validate. -/
theorem evaluateShellExemption_deeply_nested_mutating_command :
    evaluateShellExemption
      "{\"junk\":{\"a\":{\"a\":{\"a\":0}}},\"command\":\"git push -f\"}" = false := by
  native_decide

/-- A bundled force flag (`-fometa` = `-f -o meta`) must not be read as the
    attached value of `-o`. -/
theorem evaluateShellExemption_bundled_force_flag :
    evaluateShellExemption "git push -fometa origin main" = false := by
  native_decide

/-- A nested benign `command` must not shadow the top-level `cmd`. -/
theorem evaluateShellExemption_nested_command_does_not_shadow_cmd :
    evaluateShellExemption
      "{\"options\":{\"command\":\"git status\"},\"cmd\":\"git push --force origin main\"}" = false := by
  native_decide

/-- Duplicate `cmd` keys: the last (mutating) value governs. -/
theorem evaluateShellExemption_duplicate_cmd_last_wins :
    evaluateShellExemption
      "{\"cmd\":\"git status\",\"cmd\":\"git push --force origin main\"}" = false := by
  native_decide

/- A malformed trailing comma. The value pinned here is the COARSE MODEL
    expectation (`true` — the Lean string model has no mutating token); the
    Rust verdict rejects the malformed JSON outright. -/
theorem evaluateShellExemption_trailing_comma_coarse :
    evaluateShellExemption "{\"cmd\":\"git status\",}" = true := by
  native_decide

/-! ## Read-only commands

A faithful model of the read-only arms of `is_exempt_segment` in
`src/formal_kernel.rs` (`cd`/`ls`/`cat`/`head`/`tail`/`wc`/`grep`, `find`).
Any redirect keeps a command checked. The coarse `evaluateShellExemption`
above stays as it was. -/

/-- Rust `is_shell_blank`: the blanks bash splits words on. Unicode
    whitespace (U+00A0, U+0085, ...) stays inside a word. -/
def isShellBlank (c : Char) : Bool := c == ' ' || c == '\t' || c == '\n'

/-- A space or tab: the blanks a plain read-only segment may hold. -/
def isBlank (c : Char) : Bool := c == ' ' || c == '\t'

/-! ### Read-only command heads (`is_exempt_segment`) -/

def splitOn (p : Char → Bool) : List Char → List (List Char)
  | [] => [[]]
  | c :: cs =>
    let rest := splitOn p cs
    if p c then [] :: rest
    else match rest with
      | w :: ws => (c :: w) :: ws
      | [] => [[c]]

def isQuote (c : Char) : Bool := c == '\'' || c == '"'

/-- Rust `is_plain_shell_char`: the only characters a read-only segment may
    hold besides space and tab. Quotes, globs, `$`, `\`, braces, `~` and all
    non-ASCII characters fall outside it. -/
def plainChar (c : Char) : Bool :=
  c.isAlphanum || c == '.' || c == '_' || c == '-' || c == '/' || c == '=' ||
  c == ':' || c == ',' || c == '@' || c == '+'

/-- Rust `is_plain_shell_segment`: every character is plain, space or tab. -/
def plainSegment (seg : String) : Bool :=
  seg.toList.all (fun c => plainChar c || isBlank c)

/-- find actions that run commands, delete, or write files. -/
def findForbidden (a : String) : Bool :=
  a == "-exec" || a == "-execdir" || a == "-ok" || a == "-okdir" ||
  a == "-delete" || a == "-fls" || a.startsWith "-fprint"

def readOnlyHeads : List String :=
  ["cd", "ls", "cat", "head", "tail", "wc", "grep", "find"]

/-- Verdict of the read-only arms for a segment, its head (file name of the
    first token) and its arguments; `none` for any other head, which the
    pre-existing arms decide (not modelled here). A read-only head is exempt
    only when the first token is the bare name (`bare`), there is no
    env-assignment prefix (`envPrefixed`), every character is plain, and the
    segment passes the token denylist `evaluateShellExemption` (Rust
    `has_denied_shell_token`; segments hold no `&`, so its `&` checks never
    fire there). -/
def readOnlyVerdict (seg head : String) (args : List String)
    (envPrefixed : Bool := false) (bare : Bool := true) : Option Bool :=
  if head ∉ readOnlyHeads then none
  else if envPrefixed then some false
  else if !bare then some false
  else if !plainSegment seg then some false
  else if !evaluateShellExemption seg then some false
  else if head == "find" then some (!args.any findForbidden)
  else some true

/-- (3) Exempt ⇒ denylist-exempt: the read-only arms never exempt a segment
    that the token denylist rejects. -/
theorem readOnlyVerdict_exempt_passes_denylist (seg head : String)
    (args : List String) (env bare : Bool)
    (h : readOnlyVerdict seg head args env bare = some true) :
    evaluateShellExemption seg = true := by
  unfold readOnlyVerdict at h
  cases he : evaluateShellExemption seg
  · cases env <;> cases bare <;> cases plainSegment seg <;> simp_all
  · rfl

/-- Exempt ⇒ plain: an exempt read-only segment holds only plain characters,
    spaces and tabs. -/
theorem readOnlyVerdict_exempt_plain (seg head : String)
    (args : List String) (env bare : Bool)
    (h : readOnlyVerdict seg head args env bare = some true) :
    plainSegment seg = true := by
  unfold readOnlyVerdict at h
  cases hp : plainSegment seg
  · cases env <;> cases bare <;> simp_all
  · rfl

/-- (1) A read-only-head segment holding any character that is neither plain
    nor a space or tab (quote, glob, `$`, `\`, `~`, U+00A0, ...) is
    non-exempt. -/
theorem readOnly_nonplain_nonexempt (seg head : String) (args : List String)
    (env bare : Bool) (c : Char) (hh : head ∈ readOnlyHeads)
    (hc : c ∈ seg.toList) (hp : plainChar c = false) (hb : isBlank c = false) :
    readOnlyVerdict seg head args env bare = some false := by
  have hs : plainSegment seg = false := by
    simp only [plainSegment, List.all_eq_false]
    exact ⟨c, hc, by simp [hp, hb]⟩
  cases env <;> cases bare <;> simp [readOnlyVerdict, hh, hs]

/-- A read-only segment holding a redirect (`>` or `<`) is never exempt:
    neither character is plain. -/
theorem readOnly_redirect_nonexempt (seg head : String) (args : List String)
    (env bare : Bool) (hh : head ∈ readOnlyHeads)
    (h : '>' ∈ seg.toList ∨ '<' ∈ seg.toList) :
    readOnlyVerdict seg head args env bare = some false := by
  rcases h with h | h
  · exact readOnly_nonplain_nonexempt seg head args env bare '>' hh h
      (by decide) (by decide)
  · exact readOnly_nonplain_nonexempt seg head args env bare '<' hh h
      (by decide) (by decide)

/-- (2a) A read-only head with an env-assignment prefix is non-exempt
    (`LD_PRELOAD=… cat`). -/
theorem readOnly_env_prefixed_nonexempt (seg head : String) (args : List String)
    (bare : Bool) (hh : head ∈ readOnlyHeads) :
    readOnlyVerdict seg head args true bare = some false := by
  simp [readOnlyVerdict, hh]

/-- (2b) A read-only head reached through a path (`./ls`, `/usr/bin/ls`) is
    non-exempt. -/
theorem readOnly_path_head_nonexempt (seg head : String) (args : List String)
    (env : Bool) (hh : head ∈ readOnlyHeads) :
    readOnlyVerdict seg head args env false = some false := by
  cases env <;> simp [readOnlyVerdict, hh]

/-- A chain (`&&`, `;`, `|`) is exempt only when every segment is. -/
def chainVerdict (segs : List Bool) : Bool := segs.all id

/-- (4) Adding read-only heads cannot make a chain with a non-exempt segment
    exempt: one `false` segment decides the chain. -/
theorem chainVerdict_nonexempt_segment (segs : List Bool) (h : false ∈ segs) :
    chainVerdict segs = false := by
  simp only [chainVerdict, List.all_eq_false]
  exact ⟨false, h, by decide⟩

/-- find with any action that runs, deletes or writes is non-exempt. -/
theorem find_forbidden_nonexempt (args : List String) (a : String)
    (seg : String) (hm : a ∈ args) (hf : findForbidden a = true) :
    readOnlyVerdict seg "find" args = some false := by
  have : args.any findForbidden = true := List.any_eq_true.mpr ⟨a, hm, hf⟩
  unfold readOnlyVerdict
  cases plainSegment seg <;> cases evaluateShellExemption seg <;>
    simp [this, readOnlyHeads]

/-- The read-only arms add verdicts only for their own heads. -/
theorem readOnlyVerdict_other_heads (seg head : String) (args : List String)
    (env bare : Bool) (h : head ∉ readOnlyHeads) :
    readOnlyVerdict seg head args env bare = none := by
  simp [readOnlyVerdict, h]

/-! ### Whole-command verdict for read-only commands (parity rows)

Mirrors `evaluate_shell_exemption` for raw (non-JSON) commands. `none` when a
segment head is outside the read-only allowlist. -/

def isSegSep (c : Char) : Bool := c == ';' || c == '\n' || c == '|' || c == '&'

/-- `cmd.replace("&&", "")` still contains `&`: a lone background `&`. -/
def hasLoneAmp : List Char → Bool
  | '&' :: '&' :: rest => hasLoneAmp rest
  | '&' :: _ => true
  | _ :: rest => hasLoneAmp rest
  | [] => false

/-- Rust `strip_matching_quotes`: one pair of matching quotes around a token. -/
def stripQuotes (t : List Char) : List Char :=
  match t with
  | q :: rest =>
    if isQuote q && rest != [] && rest.getLast? == some q then rest.dropLast else t
  | [] => t

/-- Rust `is_env_assignment`: `NAME=…` with an ASCII identifier name. -/
def isEnvAssign (t : List Char) : Bool :=
  let name := t.takeWhile (· != '=')
  t.contains '=' &&
  (match name with
   | c :: _ => c.isAlpha || c == '_'
   | [] => false) &&
  name.all (fun c => c.isAlphanum || c == '_')

/-- Rust `Path::file_name` on a `/`-separated token: the last component that
    is not empty or `.`; the token itself when there is none or it is `..`. -/
def fileName (t : List Char) : List Char :=
  match ((splitOn (· == '/') t).filter (fun c => c != [] && c != ['.'])).getLast? with
  | some c => if c == ['.', '.'] then t else c
  | none => t

/-- A head token holding `/` is never exempt: either its file name differs
    from it (not bare) or the token itself is no read-only head. -/
theorem readOnly_slash_head_not_exempt (seg : String) (tok : List Char)
    (args : List String) (env : Bool) (hs : '/' ∈ tok) :
    readOnlyVerdict seg (String.ofList (fileName tok)) args env
      (tok == fileName tok) ≠ some true := by
  cases hb : (tok == fileName tok)
  · cases env <;> simp [readOnlyVerdict]
  · have he : fileName tok = tok := (beq_iff_eq.mp hb).symm
    have hn : String.ofList tok ∉ readOnlyHeads := by
      intro hm
      have hs' : '/' ∈ (String.ofList tok).toList := by simpa using hs
      simp only [readOnlyHeads, List.mem_cons, List.mem_nil_iff, or_false] at hm
      rcases hm with e | e | e | e | e | e | e | e <;> rw [e] at hs' <;>
        revert hs' <;> decide
    rw [he]
    simp [readOnlyVerdict, hn]

def segmentVerdict (seg : List Char) : Option Bool :=
  let toks := ((splitOn isShellBlank seg).filter (· ≠ [])).map stripQuotes
  let rest := toks.dropWhile isEnvAssign
  match rest with
  | [] => some false
  | h :: args =>
    readOnlyVerdict (String.ofList seg) (String.ofList (fileName h))
      (args.map String.ofList) (rest.length != toks.length) (h == fileName h)

def optAll : List (Option Bool) → Option Bool
  | [] => some true
  | none :: _ => none
  | some b :: rest => (optAll rest).map (b && ·)

/-- One non-exempt segment keeps the whole command from being exempt. -/
theorem optAll_some_false (l : List (Option Bool)) (h : some false ∈ l) :
    optAll l ≠ some true := by
  induction l with
  | nil => simp at h
  | cons x xs ih =>
    rcases List.mem_cons.mp h with e | m
    · subst e; cases optAll xs <;> simp [optAll]
    · cases x with
      | none => simp [optAll]
      | some b =>
        cases ho : optAll xs with
        | none => simp [optAll, ho]
        | some v =>
          have : v ≠ true := fun e => ih m (by rw [ho, e])
          cases b <;> simp_all [optAll]

/-- Rust `is_odd_whitespace`: whitespace that is not a shell blank, the union
    of Rust `char::is_whitespace` and JavaScript `\s` minus space, tab and
    LF. PowerShell splits words on some of these (U+00A0), so a word here
    could hide a flag there. -/
def oddWhitespace (c : Char) : Bool :=
  c == '\x0B' || c == '\x0C' || c == '\r' || c == '\u0085' || c == '\u00A0' ||
  c == '\u1680' || (0x2000 ≤ c.toNat && c.toNat ≤ 0x200A) || c == '\u2028' ||
  c == '\u2029' || c == '\u202F' || c == '\u205F' || c == '\u3000' ||
  c == '\uFEFF'

/-- Whole-command verdict. The odd-whitespace check comes first and covers
    every arm, so it answers `some false` even for heads outside the
    read-only allowlist (Rust refuses those commands before segmenting). -/
def readOnlyCommandVerdict (cmd : String) : Option Bool :=
  let raw := cmd.toList
  if raw.any oddWhitespace then some false
  else if raw.contains '`' || (String.ofList raw).contains "$(" then some false
  else if raw.contains '>' || raw.contains '<' then some false
  else
    let segs := (splitOn isSegSep raw).filter (fun s => s.any (! isShellBlank ·))
    if hasLoneAmp raw then some false
    else if segs.isEmpty then some false
    else optAll (segs.map segmentVerdict)

/-- A command holding odd whitespace anywhere is never exempt, whatever its
    head. -/
theorem readOnlyCommandVerdict_odd_whitespace_nonexempt (cmd : String)
    (h : cmd.toList.any oddWhitespace = true) :
    readOnlyCommandVerdict cmd = some false := by
  simp [readOnlyCommandVerdict, h]

/-- Parity rows: label, command. Labels avoid `|`. -/
def readOnlyParityCases : List (String × String) :=
  [ ("ls", "ls -la"),
    ("ls_d", "ls -d dir"),
    ("grep_F", "grep -F x f"),
    ("cat_force", "cat force.txt"),
    ("find_depth", "find . -depth"),
    ("cat", "cat Cargo.toml"),
    ("head", "head -n 5 a.txt"),
    ("tail", "tail -f log.txt"),
    ("wc", "wc -l a b"),
    ("grep", "grep -rn foo src"),
    ("cd_chain", "cd src && ls"),
    ("pipe", "cat a | grep b | wc -l"),
    ("find", "find . -name x"),
    ("find_exec", "find . -exec rm {} ;"),
    ("find_execdir", "find . -execdir rm {} +"),
    ("find_ok", "find . -ok rm {} ;"),
    ("find_okdir", "find . -okdir rm {} ;"),
    ("find_delete", "find . -delete"),
    ("find_fls", "find . -fls out"),
    ("find_fprint", "find . -fprint out"),
    ("find_fprintf", "find . -fprintf out x"),
    ("find_fprint0", "find . -fprint0 out"),
    ("find_exec_plain", "find . -exec rm x"),
    ("find_execdir_plain", "find . -execdir rm x"),
    ("find_ok_plain", "find . -ok rm x"),
    ("find_okdir_plain", "find . -okdir rm x"),
    ("fd2_devnull", "ls 2>/dev/null"),
    ("fd_dup", "ls 2>&1"),
    ("to_file", "ls > out.txt"),
    ("fd2_file", "ls 2>err.txt"),
    ("input", "cat < a.txt"),
    ("lone_amp", "ls &"),
    ("subst", "ls $(pwd)"),
    ("backtick", "ls `pwd`"),
    ("chain_find_delete", "ls && find . -delete"),
    ("find_exec_empty_quotes", "find . -ex''ec rm x"),
    ("find_exec_backslash", "find . -ex\\ec rm x"),
    ("find_ok_backslash", "find . -o\\k rm x"),
    ("find_exec_expansion", "find . ${PWD:0:0}-exec rm x"),
    ("find_exec_dollar", "find . $X-exec rm x"),
    ("find_exec_braces", "find . -{ex,}ec rm x"),
    ("grep_dollar", "grep x$ f"),
    ("cat_inner_quote", "cat 'a'\"b\"'c'"),
    ("grep_quoted_token", "grep -rn \"TODO\" src"),
    ("cat_quoted_file", "cat 'README.md'"),
    ("find_quoted_name", "find . -name '*.rs'"),
    ("find_quoted_exec", "find . '-exec' rm x"),
    ("env_cat", "LD_PRELOAD=./x.so cat a"),
    ("env_ls", "LC_ALL=C ls"),
    ("dot_slash_ls", "./ls -la"),
    ("abs_path_ls", "/usr/bin/ls -la"),
    ("find_glob_delete", "find . -?elete"),
    ("ls_tilde", "ls ~"),
    ("cat_plain_punct", "cat a,b:c@d+e=f.txt"),
    ("grep_plain", "grep -rn TODO src"),
    ("fd_dup_glued_devnull", "ls 2>&1>/dev/null"),
    ("semi_fd2_devnull", "ls;2>/dev/null cat a"),
    ("git_nbsp_config", "git -C x\u00A0-c\u00A0core.fsmonitor=calc status"),
    ("git_nbsp_output", "git diff HEAD\u00A0--output=out.txt"),
    ("git_status_nbsp", "git status\u00A0"),
    ("git_lsep_config", "git -C x\u2028-c\u2028core.fsmonitor=calc status"),
    ("ls_cr", "ls\r"),
    ("ls_nel", "ls\u0085-la"),
    ("cat_bom", "cat a\uFEFF"),
    ("ls_vt", "ls\x0B-la"),
    ("ls_ideographic", "ls\u3000-la") ]

/-- On every parity case, a command the read-only model exempts is also
    exempt under the token denylist `evaluateShellExemption`. -/
theorem readOnlyParityCases_exempt_passes_denylist :
    readOnlyParityCases.all (fun (_, cmd) =>
      readOnlyCommandVerdict cmd != some true || evaluateShellExemption cmd) = true := by
  native_decide

end NeuroStrata.ShellExemption
