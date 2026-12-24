namespace NeuroStrata.ShellExemption

/-- A total, deterministic model of the shell-exemption decision. The Rust
    implementation in `src/formal_kernel.rs::evaluate_shell_exemption` is the
    executable source of truth; this Lean counterpart exists to discharge the
    totality and determinism obligations for the gate. It is a coarse token
    denylist. Rust applies the same tokens to the read-only heads
    (`has_denied_shell_token`), so `tail -f`, `grep -F` and `ls -d` stay under
    the guard in both models; the read-only heads and redirects are decided
    by `readOnlyCommandVerdict` below, and only that model feeds the
    `SHELL_READONLY` parity rows. The JSON envelope is not modeled: Rust
    refuses a payload holding both `command` and `cmd`, and for Codex
    `exec_command` reads only `cmd` and refuses any key outside
    `EXEC_COMMAND_EXEMPT_KEYS`; those verdicts are pinned by the shared corpus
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

/-! ## Read-only commands and harmless redirects

A faithful model of two pieces of `src/formal_kernel.rs`:
`strip_harmless_redirects` (character scanner) and the read-only arms of
`is_exempt_segment` (`cd`/`ls`/`cat`/`head`/`tail`/`wc`/`grep`, `rg`, `find`).
The coarse `evaluateShellExemption` above stays as it was. -/

/-- Rust `is_shell_blank`: the blanks bash splits words on. Unicode
    whitespace (U+00A0, U+0085, ...) stays inside a word. -/
def isShellBlank (c : Char) : Bool := c == ' ' || c == '\t' || c == '\n'

/-- Rust `ends_redirect_word`: end of input, a shell blank, `;`, `|`, `&`,
    `>` or `<` (so `2>&1>/dev/null` holds two harmless redirects). -/
def wordEnd : List Char → Bool
  | [] => true
  | c :: _ => isShellBlank c || c == ';' || c == '|' || c == '&' || c == '>' || c == '<'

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

/-- Rust `starts_fd_word`: an fd number starts a word at the start of output
    or after a shell blank or a chain operator (`;`, `|`, `&`), so
    `ls;2>/dev/null cat a` drops the `2`. -/
def standsAlone : List Char → Bool
  | [] => true
  | d :: _ => isShellBlank d || d == ';' || d == '|' || d == '&'

/-- On the reversed output: a trailing fd number is removed only when it
    starts a word (`ls 2>/dev/null` drops `2`, `a2>/dev/null` keeps `a2`). -/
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
    neither `/dev/null` nor an fd, e.g. `>out.txt`. It is false for spaced
    and absolute targets (`> out.txt`, `> /tmp/x`); those are covered by the
    general `hasUnmatchedGt` below. -/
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

/-- Fail-closed (a): a redirect whose target is glued to the `>` and is not
    `/dev/null` or an fd (`>out.txt`) survives the strip, so the gate refuses
    the command. The general case (any target) is
    `redirectGate_unmatched_gt_fails`. -/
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

/-- The input holds a `>` whose following text is not a harmless redirect
    body (`&N`, or an optional `>`, blanks and `/dev/null` ending a word),
    with any target: `> out.txt`, `>> out.txt`, `> /tmp/x`, `>out.txt`,
    `>&x`, `>/dev/nullx`. -/
def hasUnmatchedGt : List Char → Bool
  | '>' :: xs => (matchRedirect xs).isNone || hasUnmatchedGt xs
  | _ :: xs => hasUnmatchedGt xs
  | [] => false

theorem hasUnmatchedGt_cons_ne (x : Char) (xs : List Char) (hx : x ≠ '>') :
    hasUnmatchedGt (x :: xs) = hasUnmatchedGt xs := by
  conv => lhs; unfold hasUnmatchedGt
  split <;> simp_all

theorem hasUnmatchedGt_append_noGt (l r : List Char) (h : '>' ∉ l) :
    hasUnmatchedGt (l ++ r) = hasUnmatchedGt r := by
  induction l with
  | nil => rfl
  | cons x xs ih =>
    have hx : x ≠ '>' := by intro e; exact h (e ▸ List.mem_cons_self)
    have hxs : '>' ∉ xs := fun m => h (List.mem_cons_of_mem _ m)
    rw [List.cons_append, hasUnmatchedGt_cons_ne _ _ hx, ih hxs]

theorem mem_of_hasUnmatchedGt (s : List Char) (h : hasUnmatchedGt s = true) :
    '>' ∈ s := by
  induction s with
  | nil => simp [hasUnmatchedGt] at h
  | cons x xs ih =>
    by_cases hx : x = '>'
    · subst hx; exact List.mem_cons_self
    · rw [hasUnmatchedGt_cons_ne _ _ hx] at h
      exact List.mem_cons_of_mem _ (ih h)

/-- The second `>` of a dropped `>> /dev/null` is itself a matched redirect. -/
theorem matchRedirect_of_afterBlank (rest r : List Char)
    (h : afterNull (rest.dropWhile isBlank) = some r) :
    matchRedirect rest = some r := by
  cases rest with
  | nil => simp [afterNull] at h
  | cons a t =>
    by_cases ha : a = '&'
    · subst ha; simp [List.dropWhile, isBlank, afterNull] at h
    · by_cases hb : a = '>'
      · subst hb; simp [List.dropWhile, isBlank, afterNull] at h
      · have e : matchRedirect (a :: t) = afterNull ((a :: t).dropWhile isBlank) := by
          unfold matchRedirect
          split <;> simp_all
        rw [e, h]

/-- A dropped redirect never hides a later `>` with an unmatched body. -/
theorem matchRedirect_keeps_unmatched (xs r : List Char)
    (h : matchRedirect xs = some r) (hb : hasUnmatchedGt xs = true) :
    hasUnmatchedGt r = true := by
  have h0 := h
  unfold matchRedirect at h
  split at h
  · rename_i rest
    split at h
    · simp at h
    · split at h
      · simp at h; subst h
        have hng : '>' ∉ ('&' :: rest.takeWhile Char.isDigit) := by
          intro hm
          rcases List.mem_cons.mp hm with e | m
          · exact absurd e (by decide)
          · have := takeWhile_true _ _ _ m
            exact absurd this (by decide)
        have hx : ('&' :: rest) = ('&' :: rest.takeWhile Char.isDigit) ++
            rest.dropWhile Char.isDigit := by
          simp [List.takeWhile_append_dropWhile]
        rw [hx, hasUnmatchedGt_append_noGt _ _ hng] at hb
        exact hb
      · simp at h
  · rename_i rest
    obtain ⟨u, hu, -, -, hng, -⟩ := afterBlank_decomp _ _ h
    have hm := matchRedirect_of_afterBlank _ _ h
    simp only [hasUnmatchedGt, hm, Option.isNone_some, Bool.false_or] at hb
    rw [hu, hasUnmatchedGt_append_noGt _ _ hng] at hb
    exact hb
  · obtain ⟨u, hu, -, -, hng, -⟩ := afterBlank_decomp _ _ h
    rw [hu, hasUnmatchedGt_append_noGt _ _ hng] at hb
    exact hb

theorem stripGo_keeps_unmatched_gt :
    ∀ (n : Nat) (s out : List Char), ('>' ∈ out ∨ hasUnmatchedGt s = true) →
      '>' ∈ stripGo n s out := by
  intro n
  induction n with
  | zero =>
    intro s out h
    simp only [stripGo]
    rcases h with m | hb
    · exact List.mem_append_left _ (List.mem_reverse.mpr m)
    · exact List.mem_append_right _ (mem_of_hasUnmatchedGt _ hb)
  | succ n ih =>
    intro s out h
    cases s with
    | nil =>
      simp only [stripGo]
      rcases h with m | hb
      · exact List.mem_reverse.mpr m
      · simp [hasUnmatchedGt] at hb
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
          · simp only [hasUnmatchedGt, hr, Option.isNone_some, Bool.false_or] at hb
            exact Or.inr (matchRedirect_keeps_unmatched _ _ hr hb)
        · exact ih _ _ (Or.inl List.mem_cons_self)
      · simp only [hc, ↓reduceIte]
        apply ih
        rcases h with m | hb
        · exact Or.inl (List.mem_cons_of_mem _ m)
        · rw [hasUnmatchedGt_cons_ne _ _ hc] at hb; exact Or.inr hb

/-- Fail-closed (b): a `>` with any target other than `/dev/null` or an fd
    (spaced, glued, absolute, appended) survives the strip, so the gate
    refuses the command. -/
theorem redirectGate_unmatched_gt_fails (s : List Char)
    (h : hasUnmatchedGt s = true) : redirectGate s = false := by
  have := stripGo_keeps_unmatched_gt (s.length + 1) s [] (Or.inr h)
  simp [redirectGate, stripHarmlessRedirects, this]

/-- Concrete: spaced, appended and absolute targets have an unmatched `>`,
    though `hasBadRedirect` misses the spaced ones. -/
theorem hasUnmatchedGt_examples :
    hasUnmatchedGt "ls > report.txt".toList = true ∧
    hasBadRedirect "ls > report.txt".toList = false ∧
    hasUnmatchedGt "ls >> out.txt".toList = true ∧
    hasUnmatchedGt "ls > /tmp/x".toList = true ∧
    hasUnmatchedGt "ls >/tmp/x".toList = true ∧
    hasUnmatchedGt "ls >&x".toList = true ∧
    hasUnmatchedGt "ls 2>/dev/null".toList = false ∧
    hasUnmatchedGt "ls >> /dev/null".toList = false := by
  native_decide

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

/-- Rust `RG_DENIED_FLAGS`: rg long flags that run another program. -/
def rgDeniedLong : List String :=
  ["--pre", "--pre-glob", "--hostname-bin", "--search-zip"]

/-- Rust `is_rg_denied_arg`: a denied long flag, exactly or as `flag=value`
    (so `--pretty` stays allowed), or any short-option token holding `z`
    (`-z` is `--search-zip` and may sit in a bundle such as `-nz`). -/
def rgForbidden (a : String) : Bool :=
  rgDeniedLong.any (fun f => a == f || a.startsWith (f ++ "=")) ||
  (a.startsWith "-" && !a.startsWith "--" && a.contains 'z')

/-- find actions that run commands, delete, or write files. -/
def findForbidden (a : String) : Bool :=
  a == "-exec" || a == "-execdir" || a == "-ok" || a == "-okdir" ||
  a == "-delete" || a == "-fls" || a.startsWith "-fprint"

def readOnlyHeads : List String :=
  ["cd", "ls", "cat", "head", "tail", "wc", "grep", "rg", "find"]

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
  else if head == "rg" then some (!args.any rgForbidden)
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

/-- (2a) A read-only head with an env-assignment prefix is non-exempt
    (`LD_PRELOAD=… cat`, `RIPGREP_CONFIG_PATH=… rg`). -/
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

/-- rg with any flag that runs a program (`--pre`, `--pre-glob`,
    `--hostname-bin`, `--search-zip`, `-z` in a bundle) is non-exempt. -/
theorem rg_forbidden_nonexempt (args : List String) (a : String)
    (seg : String) (hm : a ∈ args) (hp : rgForbidden a = true) :
    readOnlyVerdict seg "rg" args = some false := by
  have : args.any rgForbidden = true := List.any_eq_true.mpr ⟨a, hm, hp⟩
  unfold readOnlyVerdict
  cases plainSegment seg <;> cases evaluateShellExemption seg <;>
    simp [this, readOnlyHeads]

/-- rg with a `--pre` preprocessor (`--pre` or `--pre=…`) is non-exempt. -/
theorem rg_pre_nonexempt (args : List String) (a : String)
    (seg : String) (hm : a ∈ args)
    (hp : (a == "--pre" || a.startsWith "--pre=") = true) :
    readOnlyVerdict seg "rg" args = some false :=
  rg_forbidden_nonexempt args a seg hm (by
    simp only [rgForbidden, rgDeniedLong, List.any_cons, Bool.or_eq_true] at hp ⊢
    exact Or.inl (Or.inl hp))

/-- Concrete: denied rg flags match exactly or with `=value`; an unrelated
    flag that shares a prefix stays allowed. -/
theorem rgForbidden_examples :
    rgForbidden "--pre" = true ∧ rgForbidden "--pre=cat" = true ∧
    rgForbidden "--pre-glob=x" = true ∧ rgForbidden "--search-zip" = true ∧
    rgForbidden "--hostname-bin=./x" = true ∧ rgForbidden "-uz" = true ∧
    rgForbidden "--pretty" = false ∧ rgForbidden "--prefix" = false := by
  native_decide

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
      rcases hm with e | e | e | e | e | e | e | e | e <;> rw [e] at hs' <;>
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
  else
    let t := stripHarmlessRedirects raw
    let segs := (splitOn isSegSep t).filter (fun s => s.any (! isShellBlank ·))
    if !(redirectGate raw) then some false
    else if hasLoneAmp t then some false
    else if segs.isEmpty then some false
    else optAll (segs.map segmentVerdict)

/-- A command holding odd whitespace anywhere is never exempt, whatever its
    head. -/
theorem readOnlyCommandVerdict_odd_whitespace_nonexempt (cmd : String)
    (h : cmd.toList.any oddWhitespace = true) :
    readOnlyCommandVerdict cmd = some false := by
  simp [readOnlyCommandVerdict, h]

/-- Any `>` or `<` left after the harmless-redirect strip, whatever its
    target, makes the whole-command verdict non-exempt. -/
theorem readOnlyCommandVerdict_remaining_redirect_nonexempt (cmd : String)
    (h : '>' ∈ stripHarmlessRedirects cmd.toList ∨
      '<' ∈ stripHarmlessRedirects cmd.toList) :
    readOnlyCommandVerdict cmd = some false := by
  have hg : redirectGate cmd.toList = false := by
    rcases h with m | m <;> simp [redirectGate, m]
  simp [readOnlyCommandVerdict, hg]

/-- A `>` whose body is not `/dev/null` or an fd (`ls > report.txt`,
    `ls >> out.txt`, `ls > /tmp/x`) makes the command non-exempt. -/
theorem readOnlyCommandVerdict_unmatched_gt_nonexempt (cmd : String)
    (h : hasUnmatchedGt cmd.toList = true) :
    readOnlyCommandVerdict cmd = some false :=
  readOnlyCommandVerdict_remaining_redirect_nonexempt cmd (Or.inl
    (stripGo_keeps_unmatched_gt _ _ [] (Or.inr h)))

/-- An input redirect `<` anywhere makes the command non-exempt. -/
theorem readOnlyCommandVerdict_input_redirect_nonexempt (cmd : String)
    (h : '<' ∈ cmd.toList) : readOnlyCommandVerdict cmd = some false :=
  readOnlyCommandVerdict_remaining_redirect_nonexempt cmd (Or.inr
    (strip_keeps_non_redirect_char _ '<' (by decide) h))

/-- Concrete: glued harmless redirects are dropped; a glued input redirect
    or a U+00A0 after `/dev/null` keeps the command under the guard. -/
theorem redirect_glued_examples :
    redirectGate "ls 2>&1>/dev/null".toList = true ∧
    redirectGate "ls >/dev/null>/dev/null".toList = true ∧
    redirectGate "ls >/dev/null<f".toList = false ∧
    redirectGate "cat a >/dev/null\u00A0x".toList = false := by
  native_decide

/-- Parity rows: label, command. Labels avoid `|`. -/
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
    ("find_exec_plain", "find . -exec rm x"), ("find_execdir_plain", "find . -execdir rm x"),
    ("find_ok_plain", "find . -ok rm x"), ("find_okdir_plain", "find . -okdir rm x"),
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
    ("rg_nz", "rg -nz x"),
    ("dot_slash_ls", "./ls -la"),
    ("abs_path_ls", "/usr/bin/ls -la"),
    ("find_glob_delete", "find . -?elete"),
    ("rg_glob_pre", "rg x -?pre=sh"),
    ("ls_tilde", "ls ~"),
    ("cat_plain_punct", "cat a,b:c@d+e=f.txt"),
    ("grep_plain", "grep -rn TODO src"),
    ("fd_dup_glued_devnull", "ls 2>&1>/dev/null"),
    ("devnull_twice", "ls 2>/dev/null >/dev/null"),
    ("devnull_glued_twice", "ls >/dev/null>/dev/null"),
    ("devnull_glued_input", "ls >/dev/null<f"),
    ("devnull_nbsp", "cat a >/dev/null\u00A0x"),
    ("rg_pretty", "rg --pretty x src"),
    ("rg_uz", "rg -uz x"),
    ("semi_fd2_devnull", "ls;2>/dev/null cat a"),
    ("pipe_fd2_devnull", "ls|2>/dev/null cat a"),
    ("andand_fd2_devnull", "ls&&2>/dev/null cat a"),
    ("semi_fd2_file", "ls;2>err cat a"),
    ("git_nbsp_config", "git -C x\u00A0-c\u00A0core.fsmonitor=calc status"),
    ("git_nbsp_output", "git diff HEAD\u00A0--output=out.txt"),
    ("git_status_nbsp", "git status\u00A0"),
    ("git_lsep_config", "git -C x\u2028-c\u2028core.fsmonitor=calc status"),
    ("ls_cr", "ls\r"), ("ls_nel", "ls\u0085-la"), ("cat_bom", "cat a\uFEFF"),
    ("ls_vt", "ls\x0B-la"), ("ls_ideographic", "ls\u3000-la") ]

/-- On every parity case, a command the read-only model exempts is also
    exempt under the token denylist `evaluateShellExemption`. -/
theorem readOnlyParityCases_exempt_passes_denylist :
    readOnlyParityCases.all (fun (_, cmd) =>
      readOnlyCommandVerdict cmd != some true || evaluateShellExemption cmd) = true := by
  native_decide

end NeuroStrata.ShellExemption
