namespace NeuroStrata.ShellExemption

/-- A total, deterministic model of the shell-exemption decision. The Rust
    implementation in `src/formal_kernel.rs::evaluate_shell_exemption` is the
    executable source of truth; this Lean counterpart exists to discharge the
    totality and determinism obligations for the gate. It is a coarse token
    denylist. Rust applies the same tokens to the read-only heads
    (`has_denied_shell_token`), so `tail -f`, `grep -F` and `ls -d` stay under
    the guard in both models; the read-only heads and redirects are decided
    by `readOnlyCommandVerdict` below, and only that model feeds the
    `SHELL_READONLY` parity rows. -/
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

/-! ## Read-only commands and harmless redirects

A faithful model of two pieces of `src/formal_kernel.rs`:
`strip_harmless_redirects` (character scanner) and the read-only arms of
`is_exempt_segment` (`cd`/`ls`/`cat`/`head`/`tail`/`wc`/`grep`, `rg`, `find`).
The coarse `evaluateShellExemption` above stays as it was. -/

/-- Rust `char::is_whitespace` (Unicode White_Space), listed exactly. -/
def rustWs (c : Char) : Bool :=
  let n := c.toNat
  (0x09 ≤ n && n ≤ 0x0D) || n == 0x20 || n == 0x85 || n == 0xA0 ||
  n == 0x1680 || (0x2000 ≤ n && n ≤ 0x200A) || n == 0x2028 || n == 0x2029 ||
  n == 0x202F || n == 0x205F || n == 0x3000

/-- Rust `ends_redirect_word`: end of input, whitespace, `;`, `|` or `&`. -/
def wordEnd : List Char → Bool
  | [] => true
  | c :: _ => rustWs c || c == ';' || c == '|' || c == '&'

/-- `/dev/null` followed by a word end; returns the rest of the input. -/
def afterNull : List Char → Option (List Char)
  | '/' :: 'd' :: 'e' :: 'v' :: '/' :: 'n' :: 'u' :: 'l' :: 'l' :: t =>
      if wordEnd t then some t else none
  | _ => none

def isBlank (c : Char) : Bool := c == ' ' || c == '\t'

/-- What may follow a `>` for the redirect to be dropped: `&N` (fd
    duplication) or `>`? blanks `/dev/null`. Returns the input after it. -/
def matchRedirect : List Char → Option (List Char)
  | '&' :: rest =>
      if (rest.takeWhile Char.isDigit).isEmpty then none
      else if wordEnd (rest.dropWhile Char.isDigit) then
        some (rest.dropWhile Char.isDigit)
      else none
  | '>' :: rest => afterNull (rest.dropWhile isBlank)
  | rest => afterNull (rest.dropWhile isBlank)

/-- An fd number stands as its own word: start of output or whitespace. -/
def standsAlone : List Char → Bool
  | [] => true
  | d :: _ => rustWs d

/-- On the reversed output: a trailing fd number is removed only when it
    stands as its own word (`ls 2>/dev/null` drops `2`, `a2>/dev/null`
    keeps `a2`). -/
def dropFd : List Char → List Char
  | [] => []
  | c :: cs =>
      if c.isDigit && standsAlone (cs.dropWhile Char.isDigit) then
        cs.dropWhile Char.isDigit
      else c :: cs

/-- The scanner; `out` is the output so far, reversed. Each step consumes at
    least one character, so `input.length + 1` fuel always suffices; with no
    fuel left the rest is kept unchanged (never drops anything). -/
def stripGo : Nat → List Char → List Char → List Char
  | 0, s, out => out.reverse ++ s
  | _ + 1, [], out => out.reverse
  | n + 1, c :: cs, out =>
      if c = '>' then
        match matchRedirect cs with
        | some r => stripGo n r (dropFd out)
        | none => stripGo n cs (c :: out)
      else stripGo n cs (c :: out)

def stripHarmlessRedirects (s : List Char) : List Char :=
  stripGo (s.length + 1) s []

/-- After stripping, any remaining `>` or `<` fails the command closed. -/
def redirectGate (s : List Char) : Bool :=
  let t := stripHarmlessRedirects s
  !(t.contains '>' || t.contains '<')

/-- A `>` whose next character cannot start a harmless redirect body. -/
def badAfterGt (c : Char) : Bool :=
  !(c == '&' || c == '>' || isBlank c || c == '/')

/-- The input holds a redirect whose target starts right after the `>` and is
    neither `/dev/null` nor an fd, e.g. `>out.txt`. Spaced and absolute
    targets (`> out.txt`, `> /tmp/x`) are covered by the concrete theorems
    `redirectGate_spaced_file_fails` and `redirectGate_absolute_file_fails`. -/
def hasBadRedirect : List Char → Bool
  | '>' :: c :: rest => badAfterGt c || hasBadRedirect (c :: rest)
  | _ :: rest => hasBadRedirect rest
  | [] => false

/-- Every character a dropped redirect can consist of. -/
def redirectChar (c : Char) : Bool :=
  c == '&' || c == '>' || c.isDigit || isBlank c ||
  c == '/' || c == 'd' || c == 'e' || c == 'v' || c == 'n' || c == 'u' || c == 'l'

def nullDev : List Char := ['/', 'd', 'e', 'v', '/', 'n', 'u', 'l', 'l']

theorem hasBadRedirect_cons_ne (x : Char) (xs : List Char) (hx : x ≠ '>') :
    hasBadRedirect (x :: xs) = hasBadRedirect xs := by
  conv => lhs; unfold hasBadRedirect
  split <;> simp_all

theorem hasBadRedirect_append_noGt (l r : List Char) (h : '>' ∉ l) :
    hasBadRedirect (l ++ r) = hasBadRedirect r := by
  induction l with
  | nil => rfl
  | cons x xs ih =>
    have hx : x ≠ '>' := by intro e; exact h (e ▸ List.mem_cons_self)
    have hxs : '>' ∉ xs := fun m => h (List.mem_cons_of_mem _ m)
    rw [List.cons_append, hasBadRedirect_cons_ne _ _ hx, ih hxs]

theorem mem_of_hasBadRedirect (s : List Char) (h : hasBadRedirect s = true) :
    '>' ∈ s := by
  induction s with
  | nil => simp [hasBadRedirect] at h
  | cons x xs ih =>
    by_cases hx : x = '>'
    · subst hx; exact List.mem_cons_self
    · rw [hasBadRedirect_cons_ne _ _ hx] at h
      exact List.mem_cons_of_mem _ (ih h)

theorem mem_dropWhile_of_false (p : Char → Bool) (c : Char) (hc : p c = false) :
    ∀ l : List Char, c ∈ l → c ∈ l.dropWhile p := by
  intro l
  induction l with
  | nil => simp
  | cons a l ih =>
    intro h
    simp only [List.dropWhile]
    cases hpa : p a
    · exact h
    · rcases List.mem_cons.mp h with e | m
      · subst e; simp_all
      · exact ih m

theorem mem_dropFd (out : List Char) (c : Char) (hc : c.isDigit = false)
    (h : c ∈ out) : c ∈ dropFd out := by
  cases out with
  | nil => simp at h
  | cons d ds =>
    simp only [dropFd]
    split
    · rename_i hd
      simp only [Bool.and_eq_true] at hd
      rcases List.mem_cons.mp h with e | m
      · subst e; simp_all
      · exact mem_dropWhile_of_false _ _ hc _ m
    · exact h

theorem takeWhile_true (p : Char → Bool) :
    ∀ (l : List Char) (x : Char), x ∈ l.takeWhile p → p x = true := by
  intro l
  induction l with
  | nil => simp
  | cons a l ih =>
    intro x hx
    simp only [List.takeWhile] at hx
    cases hpa : p a
    · simp [hpa] at hx
    · simp only [hpa] at hx
      rcases List.mem_cons.mp hx with e | m
      · subst e; exact hpa
      · exact ih x m

theorem afterNull_some (l r : List Char) (h : afterNull l = some r) :
    l = nullDev ++ r := by
  unfold afterNull at h
  split at h
  · split at h <;> simp_all [nullDev]
  · simp at h

theorem afterBlank_decomp (rest r : List Char)
    (h : afterNull (rest.dropWhile isBlank) = some r) :
    ∃ u, rest = u ++ r ∧ u ≠ [] ∧ (∀ ch ∈ u, redirectChar ch = true) ∧
      '>' ∉ u ∧ (∀ y, u.head? = some y → badAfterGt y = false) := by
  have hn := afterNull_some _ _ h
  refine ⟨rest.takeWhile isBlank ++ nullDev, ?_, ?_, ?_, ?_, ?_⟩
  · rw [List.append_assoc, ← hn, List.takeWhile_append_dropWhile]
  · simp [nullDev]
  · intro ch hm
    rcases List.mem_append.mp hm with m | m
    · have := takeWhile_true _ _ _ m
      simp [redirectChar, this]
    · simp only [nullDev, List.mem_cons, List.mem_nil_iff, or_false] at m
      rcases m with e | e | e | e | e | e | e | e | e <;> subst e <;> decide
  · intro hm
    rcases List.mem_append.mp hm with m | m
    · have := takeWhile_true _ _ _ m
      simp [isBlank] at this
    · simp [nullDev] at m
  · intro y hy
    cases ht : rest.takeWhile isBlank with
    | nil => simp [ht, nullDev] at hy; subst hy; decide
    | cons a as =>
      rw [ht] at hy
      simp at hy
      subst hy
      have : isBlank a = true := takeWhile_true _ _ _ (ht ▸ List.mem_cons_self)
      simp [badAfterGt, this]

theorem matchRedirect_decomp (xs r : List Char) (h : matchRedirect xs = some r) :
    ∃ u, xs = u ++ r ∧ (∀ ch ∈ u, redirectChar ch = true) := by
  unfold matchRedirect at h
  split at h
  · rename_i rest
    split at h
    · simp at h
    · split at h
      · simp at h; subst h
        refine ⟨'&' :: rest.takeWhile Char.isDigit, ?_, ?_⟩
        · rw [List.cons_append, List.takeWhile_append_dropWhile]
        · intro ch hm
          rcases List.mem_cons.mp hm with e | m
          · subst e; decide
          · have := takeWhile_true _ _ _ m
            simp [redirectChar, this]
      · simp at h
  · rename_i rest
    obtain ⟨u, hu, -, hc, -, -⟩ := afterBlank_decomp _ _ h
    refine ⟨'>' :: u, by simp [hu], ?_⟩
    intro ch hm
    rcases List.mem_cons.mp hm with e | m
    · subst e; decide
    · exact hc ch m
  · obtain ⟨u, hu, -, hc, -, -⟩ := afterBlank_decomp _ _ h
    exact ⟨u, hu, hc⟩

/-- A dropped redirect never hides a later redirect to another target. -/
theorem matchRedirect_keeps_bad (xs r : List Char) (h : matchRedirect xs = some r)
    (hb : hasBadRedirect ('>' :: xs) = true) : hasBadRedirect r = true := by
  have viaU : ∀ u, ('>' :: xs) = '>' :: (u ++ r) → u ≠ [] → '>' ∉ u →
      (∀ y, u.head? = some y → badAfterGt y = false) → hasBadRedirect r = true := by
    intro u hx hne hng hhd
    cases u with
    | nil => exact absurd rfl hne
    | cons y u' =>
      rw [hx] at hb
      simp only [List.cons_append, hasBadRedirect] at hb
      rw [hhd y rfl, Bool.false_or, ← List.cons_append,
        hasBadRedirect_append_noGt _ _ hng] at hb
      exact hb
  unfold matchRedirect at h
  split at h
  · rename_i rest
    split at h
    · simp at h
    · rename_i hne
      split at h
      · simp at h; subst h
        apply viaU ('&' :: rest.takeWhile Char.isDigit)
        · simp [List.takeWhile_append_dropWhile]
        · simp
        · intro hm
          rcases List.mem_cons.mp hm with e | m
          · exact absurd e (by decide)
          · have := takeWhile_true _ _ _ m
            exact absurd this (by decide)
        · intro y hy; simp at hy; subst hy; decide
      · simp at h
  · rename_i rest
    obtain ⟨u, hu, hne, -, hng, hhd⟩ := afterBlank_decomp _ _ h
    have hb' : hasBadRedirect ('>' :: rest) = true := by
      simp only [hasBadRedirect] at hb
      simpa [badAfterGt] using hb
    cases u with
    | nil => exact absurd rfl hne
    | cons y u' =>
      rw [hu] at hb'
      simp only [List.cons_append, hasBadRedirect] at hb'
      rw [hhd y rfl, Bool.false_or, ← List.cons_append,
        hasBadRedirect_append_noGt _ _ hng] at hb'
      exact hb'
  · obtain ⟨u, hu, hne, -, hng, hhd⟩ := afterBlank_decomp _ _ h
    exact viaU u (by rw [hu]) hne hng hhd

theorem stripGo_keeps_gt :
    ∀ (n : Nat) (s out : List Char), ('>' ∈ out ∨ hasBadRedirect s = true) →
      '>' ∈ stripGo n s out := by
  intro n
  induction n with
  | zero =>
    intro s out h
    simp only [stripGo]
    rcases h with m | hb
    · exact List.mem_append_left _ (List.mem_reverse.mpr m)
    · exact List.mem_append_right _ (mem_of_hasBadRedirect _ hb)
  | succ n ih =>
    intro s out h
    cases s with
    | nil =>
      simp only [stripGo]
      rcases h with m | hb
      · exact List.mem_reverse.mpr m
      · simp [hasBadRedirect] at hb
    | cons c cs =>
      simp only [stripGo]
      by_cases hc : c = '>'
      · subst hc
        simp only [↓reduceIte]
        split
        · rename_i r hr
          apply ih
          rcases h with m | hb
          · exact Or.inl (mem_dropFd _ _ (by decide) m)
          · exact Or.inr (matchRedirect_keeps_bad _ _ hr hb)
        · exact ih _ _ (Or.inl List.mem_cons_self)
      · simp only [hc, ↓reduceIte]
        apply ih
        rcases h with m | hb
        · exact Or.inl (List.mem_cons_of_mem _ m)
        · rw [hasBadRedirect_cons_ne _ _ hc] at hb; exact Or.inr hb

theorem stripGo_keeps_char (ch : Char) (hch : redirectChar ch = false) :
    ∀ (n : Nat) (s out : List Char), (ch ∈ out ∨ ch ∈ s) →
      ch ∈ stripGo n s out := by
  have hd : ch.isDigit = false := by
    simp [redirectChar] at hch; simp [hch]
  intro n
  induction n with
  | zero =>
    intro s out h
    simp only [stripGo]
    rcases h with m | m
    · exact List.mem_append_left _ (List.mem_reverse.mpr m)
    · exact List.mem_append_right _ m
  | succ n ih =>
    intro s out h
    cases s with
    | nil =>
      simp only [stripGo]
      rcases h with m | m
      · exact List.mem_reverse.mpr m
      · simp at m
    | cons c cs =>
      simp only [stripGo]
      have hne : c = '>' → ch ≠ c := by
        intro e1 e2; subst e1; subst e2; simp [redirectChar] at hch
      split
      · rename_i hc
        split
        · rename_i r hr
          apply ih
          rcases h with m | m
          · exact Or.inl (mem_dropFd _ _ hd m)
          · rcases List.mem_cons.mp m with e | m
            · exact absurd e (hne hc)
            · obtain ⟨u, hu, hu'⟩ := matchRedirect_decomp _ _ hr
              rw [hu] at m
              rcases List.mem_append.mp m with mu | mr
              · rw [hu' ch mu] at hch; simp at hch
              · exact Or.inr mr
        · apply ih
          rcases h with m | m
          · exact Or.inl (List.mem_cons_of_mem _ m)
          · rcases List.mem_cons.mp m with e | m
            · exact Or.inl (e ▸ List.mem_cons_self)
            · exact Or.inr m
      · apply ih
        rcases h with m | m
        · exact Or.inl (List.mem_cons_of_mem _ m)
        · rcases List.mem_cons.mp m with e | m
          · exact Or.inl (e ▸ List.mem_cons_self)
          · exact Or.inr m

/-- Fail-closed (a): a redirect to anything but `/dev/null` or an fd survives
    the strip, so the gate refuses the command. -/
theorem redirectGate_bad_redirect_fails (s : List Char)
    (h : hasBadRedirect s = true) : redirectGate s = false := by
  have := stripGo_keeps_gt (s.length + 1) s [] (Or.inr h)
  simp [redirectGate, stripHarmlessRedirects, this]

/-- Fail-closed (a'): an input redirect `<` is never stripped. -/
theorem redirectGate_input_redirect_fails (s : List Char)
    (h : '<' ∈ s) : redirectGate s = false := by
  have := stripGo_keeps_char '<' (by decide) (s.length + 1) s [] (Or.inr h)
  simp [redirectGate, stripHarmlessRedirects, this]

/-- The strip deletes only redirect characters: every other character of the
    command (command names, file names, `$`, `;`, `|`, quotes) is kept. -/
theorem strip_keeps_non_redirect_char (s : List Char) (ch : Char)
    (hch : redirectChar ch = false) (h : ch ∈ s) :
    ch ∈ stripHarmlessRedirects s :=
  stripGo_keeps_char ch hch _ s [] (Or.inr h)

/-- Concrete: a spaced redirect to a file is refused. -/
theorem redirectGate_spaced_file_fails :
    redirectGate "ls > out.txt".toList = false := by native_decide

/-- Concrete: a redirect to an absolute file path, spaced or not, is refused. -/
theorem redirectGate_absolute_file_fails :
    redirectGate "ls > /tmp/x".toList = false ∧
    redirectGate "ls >/tmp/x".toList = false := by native_decide

/-! ### Read-only command heads (`is_exempt_segment`) -/

def splitOn (p : Char → Bool) : List Char → List (List Char)
  | [] => [[]]
  | c :: cs =>
    let rest := splitOn p cs
    if p c then [] :: rest
    else match rest with
      | w :: ws => (c :: w) :: ws
      | [] => [[c]]

/-- Rust `split_whitespace` (empty words are harmless to every check). -/
def wsTokens (s : List Char) : List (List Char) := splitOn rustWs s

def isQuote (c : Char) : Bool := c == '\'' || c == '"'

/-- Rust `is_unsafe_shell_token`: a quote, `{` or `}` anywhere, unless the
    token is one matching pair of quotes around text with no further quote. -/
def tokenUnsafe (t : List Char) : Bool :=
  match t with
  | q :: rest =>
    if isQuote q && rest != [] && rest.getLast? == some q then
      rest.dropLast.any isQuote
    else t.any (fun c => isQuote c || c == '{' || c == '}')
  | [] => false

/-- `\` or `$`: an escape or an expansion. -/
def escOrExpansion (c : Char) : Bool := c == '\\' || c == '$'

/-- Rust `has_unsafe_shell_quoting`: quoting, escapes and expansions can
    build a flag the read-only checks never see (`-ex''ec`, `-ex\ec`,
    `${X}-exec`, `-{ex,}ec`). -/
def unsafeShellQuoting (seg : String) : Bool :=
  seg.toList.any escOrExpansion || (wsTokens seg.toList).any tokenUnsafe

/-- rg flags that run another program (Rust `RG_DENIED_FLAGS` and
    `is_rg_denied_arg`): `--pre`/`--pre-glob`, `--hostname-bin`,
    `--search-zip`, and any short-option token holding `z`. -/
def rgForbidden (a : String) : Bool :=
  a.startsWith "--pre" || a.startsWith "--hostname-bin" ||
  a.startsWith "--search-zip" ||
  (a.startsWith "-" && !a.startsWith "--" && a.contains 'z')

/-- find actions that run commands, delete, or write files. -/
def findForbidden (a : String) : Bool :=
  a == "-exec" || a == "-execdir" || a == "-ok" || a == "-okdir" ||
  a == "-delete" || a == "-fls" || a.startsWith "-fprint"

/-- Verdict of the read-only arms for a segment, its head and its arguments;
    `none` for any other head, which the pre-existing arms decide (not
    modelled here). A read-only head is exempt only when the segment also
    passes the token denylist `evaluateShellExemption` (owner rule: a command
    holding a delete or force token stays checked). Rust checks the same
    tokens on the segment (`has_denied_shell_token`); segments hold no `&`,
    so the denylist's `" & "` and trailing `" &"` checks never fire there.
    An env-assignment prefix (`envPrefixed`) or unsafe quoting also keeps a
    read-only head under the guard. -/
def readOnlyVerdict (seg head : String) (args : List String)
    (envPrefixed : Bool := false) : Option Bool :=
  let heads := ["cd", "ls", "cat", "head", "tail", "wc", "grep", "rg", "find"]
  if head ∉ heads then none
  else if envPrefixed then some false
  else if unsafeShellQuoting seg then some false
  else if !evaluateShellExemption seg then some false
  else if head == "rg" then some (!args.any rgForbidden)
  else if head == "find" then some (!args.any findForbidden)
  else some true

/-- Exempt ⇒ denylist-exempt: the read-only arms never exempt a segment
    that the token denylist rejects. -/
theorem readOnlyVerdict_exempt_passes_denylist (seg head : String)
    (args : List String) (env : Bool)
    (h : readOnlyVerdict seg head args env = some true) :
    evaluateShellExemption seg = true := by
  unfold readOnlyVerdict at h
  cases he : evaluateShellExemption seg
  · cases env <;> cases unsafeShellQuoting seg <;> simp_all
  · rfl

/-- A chain (`&&`, `;`, `|`) is exempt only when every segment is. -/
def chainVerdict (segs : List Bool) : Bool := segs.all id

/-- (b) Adding read-only heads cannot make a chain with a non-exempt segment
    exempt: one `false` segment decides the chain. -/
theorem chainVerdict_nonexempt_segment (segs : List Bool) (h : false ∈ segs) :
    chainVerdict segs = false := by
  simp only [chainVerdict, List.all_eq_false]
  exact ⟨false, h, by decide⟩

/-- (c) find with any action that runs, deletes or writes is non-exempt. -/
theorem find_forbidden_nonexempt (args : List String) (a : String)
    (seg : String) (hm : a ∈ args) (hf : findForbidden a = true) :
    readOnlyVerdict seg "find" args = some false := by
  have : args.any findForbidden = true := List.any_eq_true.mpr ⟨a, hm, hf⟩
  unfold readOnlyVerdict
  cases unsafeShellQuoting seg <;> cases evaluateShellExemption seg <;> simp [this]

/-- rg with any flag that runs a program (`--pre`, `--pre-glob`,
    `--hostname-bin`, `--search-zip`, `-z` in a bundle) is non-exempt. -/
theorem rg_forbidden_nonexempt (args : List String) (a : String)
    (seg : String) (hm : a ∈ args) (hp : rgForbidden a = true) :
    readOnlyVerdict seg "rg" args = some false := by
  have : args.any rgForbidden = true := List.any_eq_true.mpr ⟨a, hm, hp⟩
  unfold readOnlyVerdict
  cases unsafeShellQuoting seg <;> cases evaluateShellExemption seg <;> simp [this]

/-- rg with a `--pre` preprocessor is non-exempt. -/
theorem rg_pre_nonexempt (args : List String) (a : String)
    (seg : String) (hm : a ∈ args) (hp : a.startsWith "--pre" = true) :
    readOnlyVerdict seg "rg" args = some false :=
  rg_forbidden_nonexempt args a seg hm (by simp [rgForbidden, hp])

/-- A read-only head with an env-assignment prefix is non-exempt
    (`LD_PRELOAD=… cat`, `RIPGREP_CONFIG_PATH=… rg`). -/
theorem readOnly_env_prefixed_nonexempt (seg head : String) (args : List String)
    (hh : head ∈ ["cd", "ls", "cat", "head", "tail", "wc", "grep", "rg", "find"]) :
    readOnlyVerdict seg head args true = some false := by
  simp [readOnlyVerdict, hh]

/-- A read-only-head segment holding any `\` or `$` is non-exempt. -/
theorem readOnly_esc_or_expansion_nonexempt (seg head : String)
    (args : List String) (env : Bool) (c : Char)
    (hh : head ∈ ["cd", "ls", "cat", "head", "tail", "wc", "grep", "rg", "find"])
    (hc : c ∈ seg.toList) (he : escOrExpansion c = true) :
    readOnlyVerdict seg head args env = some false := by
  have hu : unsafeShellQuoting seg = true := by
    simp only [unsafeShellQuoting, Bool.or_eq_true]
    exact Or.inl (List.any_eq_true.mpr ⟨c, hc, he⟩)
  cases env <;> simp [readOnlyVerdict, hh, hu]

/-- A read-only-head segment with a token that holds a quote, `{` or `}`
    outside one whole matching pair of quotes is non-exempt. -/
theorem readOnly_unsafe_token_nonexempt (seg head : String)
    (args : List String) (env : Bool) (t : List Char)
    (hh : head ∈ ["cd", "ls", "cat", "head", "tail", "wc", "grep", "rg", "find"])
    (ht : t ∈ wsTokens seg.toList) (hu : tokenUnsafe t = true) :
    readOnlyVerdict seg head args env = some false := by
  have hq : unsafeShellQuoting seg = true := by
    simp only [unsafeShellQuoting, Bool.or_eq_true]
    exact Or.inr (List.any_eq_true.mpr ⟨t, ht, hu⟩)
  cases env <;> simp [readOnlyVerdict, hh, hq]

/-- Concrete: the reported bypass tokens are unsafe; a whole quoted token
    with no inner quote is not. -/
theorem tokenUnsafe_examples :
    tokenUnsafe "-ex''ec".toList = true ∧ tokenUnsafe "--p''re=./x".toList = true ∧
    tokenUnsafe "-{ex,}ec".toList = true ∧ tokenUnsafe "'a'\"b\"".toList = true ∧
    tokenUnsafe "'*.rs'".toList = false ∧ tokenUnsafe "\"x\"".toList = false := by
  native_decide

/-- The read-only arms add verdicts only for their own heads. -/
theorem readOnlyVerdict_other_heads (seg head : String) (args : List String)
    (h : head ∉ ["cd", "ls", "cat", "head", "tail", "wc", "grep", "rg", "find"]) :
    readOnlyVerdict seg head args = none := by
  simp only [List.mem_cons, List.mem_nil_iff, or_false, not_or] at h
  obtain ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9⟩ := h
  simp [readOnlyVerdict, h1, h2, h3, h4, h5, h6, h7, h8, h9]

/-! ### Whole-command verdict for read-only commands (parity rows)

Mirrors `evaluate_shell_exemption` for raw (non-JSON) commands whose
segments contain no quotes, env assignments or paths in the head, i.e. the
shapes the parity rows use. `none` when a segment head is outside the
read-only allowlist. -/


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

def segmentVerdict (seg : List Char) : Option Bool :=
  let toks := ((splitOn rustWs seg).filter (· ≠ [])).map stripQuotes
  let rest := toks.dropWhile isEnvAssign
  match rest with
  | [] => some false
  | h :: args =>
    readOnlyVerdict (String.ofList seg) (String.ofList h) (args.map String.ofList)
      (rest.length != toks.length)

def optAll : List (Option Bool) → Option Bool
  | [] => some true
  | none :: _ => none
  | some b :: rest => (optAll rest).map (b && ·)

def readOnlyCommandVerdict (cmd : String) : Option Bool :=
  let raw := cmd.toList
  if raw.contains '`' || (String.ofList raw).contains "$(" then some false
  else
    let t := stripHarmlessRedirects raw
    let segs := (splitOn isSegSep t).filter (fun s => s.any (! rustWs ·))
    if !(redirectGate raw) then some false
    else if hasLoneAmp t then some false
    else if segs.isEmpty then some false
    else optAll (segs.map segmentVerdict)

/-- Parity rows: label, command. Labels avoid `|`; heads carry no path so
    the model above applies. -/
def readOnlyParityCases : List (String × String) :=
  [ ("ls", "ls -la"), ("ls_d", "ls -d dir"), ("grep_F", "grep -F x f"),
    ("rg_F", "rg -F x src"), ("cat_force", "cat force.txt"), ("find_depth", "find . -depth"), ("cat", "cat Cargo.toml"), ("head", "head -n 5 a.txt"),
    ("tail", "tail -f log.txt"), ("wc", "wc -l a b"), ("grep", "grep -rn foo src"),
    ("cd_chain", "cd src && ls"), ("pipe", "cat a | grep b | wc -l"),
    ("rg", "rg -n foo"), ("rg_pre", "rg --pre cat foo"), ("rg_pre_eq", "rg --pre=cat foo"),
    ("rg_pre_glob", "rg --pre-glob x foo"),
    ("find", "find . -name x"), ("find_exec", "find . -exec rm {} ;"),
    ("find_execdir", "find . -execdir rm {} +"), ("find_ok", "find . -ok rm {} ;"),
    ("find_okdir", "find . -okdir rm {} ;"), ("find_delete", "find . -delete"),
    ("find_fls", "find . -fls out"), ("find_fprint", "find . -fprint out"),
    ("find_fprintf", "find . -fprintf out x"), ("find_fprint0", "find . -fprint0 out"),
    ("devnull", "ls >/dev/null"), ("devnull_sp", "ls > /dev/null"),
    ("devnull_append", "ls >> /dev/null"), ("fd2_devnull", "ls 2>/dev/null"),
    ("fd_dup", "ls 2>&1"), ("fd_dup_bare", "ls >&2"), ("fd_dup_chain", "ls 2>&1 && wc -l a"),
    ("to_file", "ls > out.txt"), ("append_file", "ls >> out.txt"),
    ("fd2_file", "ls 2>err.txt"), ("devnull_suffix", "ls >/dev/nullx"),
    ("devnull_path", "ls >/dev/null/x"), ("fd_dup_nodigit", "ls >&x"),
    ("input", "cat < a.txt"), ("glued_fd", "ls a2>/dev/null"),
    ("lone_amp", "ls &"), ("subst", "ls $(pwd)"), ("backtick", "ls `pwd`"),
    ("chain_find_delete", "ls && find . -delete"),
    ("chain_rg_pre", "cat a; rg --pre x y"),
    ("find_exec_empty_quotes", "find . -ex''ec rm x"),
    ("find_exec_backslash", "find . -ex\\ec rm x"),
    ("find_ok_backslash", "find . -o\\k rm x"),
    ("find_exec_expansion", "find . ${PWD:0:0}-exec rm x"),
    ("find_exec_dollar", "find . $X-exec rm x"),
    ("find_exec_braces", "find . -{ex,}ec rm x"),
    ("rg_pre_empty_quotes", "rg --p''re=./x.sh y"),
    ("rg_pre_backslash", "rg --p\\re ./x.sh y"),
    ("grep_dollar", "grep x$ f"),
    ("cat_inner_quote", "cat 'a'\"b\"'c'"),
    ("grep_quoted_token", "grep -rn \"TODO\" src"),
    ("cat_quoted_file", "cat 'README.md'"),
    ("find_quoted_name", "find . -name '*.rs'"),
    ("find_quoted_exec", "find . '-exec' rm x"),
    ("env_rg", "RIPGREP_CONFIG_PATH=./cfg rg x"),
    ("env_cat", "LD_PRELOAD=./x.so cat a"),
    ("env_ls", "LC_ALL=C ls"),
    ("rg_hostname_bin", "rg --hostname-bin=./evil x"),
    ("rg_hostname_bin_sp", "rg --hostname-bin ./evil x"),
    ("rg_pre_glob_eq", "rg --pre-glob=x y"),
    ("rg_search_zip", "rg --search-zip x"),
    ("rg_z", "rg -z x"),
    ("rg_nz", "rg -nz x") ]

/-- On every parity case, a command the read-only model exempts is also
    exempt under the token denylist `evaluateShellExemption`. -/
theorem readOnlyParityCases_exempt_passes_denylist :
    readOnlyParityCases.all (fun (_, cmd) =>
      readOnlyCommandVerdict cmd != some true || evaluateShellExemption cmd) = true := by
  native_decide

end NeuroStrata.ShellExemption
