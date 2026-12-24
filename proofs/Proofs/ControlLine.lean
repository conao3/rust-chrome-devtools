import Proofs.TargetUrl

/-!
# Fields of a control line

A model of `encode_control_field`, `encode_control_error` and `decode_control_field` in
`src/router/control.rs`. A text is the list of its characters, each one the list of its UTF-8
bytes. The two encoders differ only in the characters they escape, so the model takes that choice
as the parameter `escaped`.
-/

namespace ControlLine

open TargetUrl (Byte hexDigit percent)

def encode (escaped : List Byte → Bool) (text : List (List Byte)) : List Byte :=
  text.flatMap fun char => if escaped char then char.flatMap percent else char

/-- `char::to_digit(16)` -/
def digit (b : Byte) : Option Nat :=
  if 48 ≤ b.val ∧ b.val ≤ 57 then some (b.val - 48)
  else if 65 ≤ b.val ∧ b.val ≤ 70 then some (b.val - 55)
  else if 97 ≤ b.val ∧ b.val ≤ 102 then some (b.val - 87)
  else none

/-- The byte of an escape at the head of the line, with the rest of the line. -/
def escape : List Byte → Option (Byte × List Byte)
  | b :: hi :: lo :: rest =>
    if b = 37 then
      match digit hi, digit lo with
      | some h, some l => some (Fin.ofNat 256 (h * 16 + l), rest)
      | _, _ => none
    else none
  | _ => none

theorem escape_shortens {line rest : List Byte} {b : Byte} (h : escape line = some (b, rest)) :
    rest.length < line.length := by
  unfold escape at h
  split at h
  . split at h
    . split at h
      . cases h; simp; omega
      . cases h
    . cases h
  . cases h

def decode (line : List Byte) : List Byte :=
  match _h : escape line with
  | some (b, rest) => b :: decode rest
  | none =>
    match line with
    | [] => []
    | b :: rest => b :: decode rest
termination_by line.length
decreasing_by
  . exact escape_shortens _h
  . simp

set_option maxRecDepth 4096 in
theorem digits_of_byte : ∀ b : Byte,
    digit (hexDigit ⟨b.val / 16, by omega⟩) = some (b.val / 16) ∧
    digit (hexDigit ⟨b.val % 16, by omega⟩) = some (b.val % 16) := by
  decide

theorem escape_percent (b : Byte) (rest : List Byte) :
    escape (percent b ++ rest) = some (b, rest) := by
  have ⟨hi, lo⟩ := digits_of_byte b
  have value : b.val / 16 * 16 + b.val % 16 = b.val := by omega
  simp only [percent, List.cons_append, List.nil_append, escape, hi, lo, value, ite_true]
  congr 2
  exact Fin.ext (Nat.mod_eq_of_lt b.isLt)

theorem decode_percent (b : Byte) (rest : List Byte) :
    decode (percent b ++ rest) = b :: decode rest := by
  rw [decode]
  split
  . next h => rw [escape_percent] at h; cases h; rfl
  . next h => rw [escape_percent] at h; cases h

theorem decode_plain (b : Byte) (rest : List Byte) (h : b ≠ 37) :
    decode (b :: rest) = b :: decode rest := by
  have none : escape (b :: rest) = none := by
    unfold escape
    split
    . next heq => cases heq; simp [h]
    . rfl
  rw [decode]
  split
  . next h' => rw [none] at h'; cases h'
  . rfl

theorem decode_escaped_char (char rest : List Byte) :
    decode (char.flatMap percent ++ rest) = char ++ decode rest := by
  induction char with
  | nil => rfl
  | cons b bs ih => simp [List.append_assoc, decode_percent, ih]

theorem decode_plain_char (char rest : List Byte) (h : (37 : Byte) ∉ char) :
    decode (char ++ rest) = char ++ decode rest := by
  induction char with
  | nil => rfl
  | cons b bs ih =>
    simp only [List.mem_cons, not_or] at h
    simp [decode_plain b _ (Ne.symm h.1), ih h.2]

/-- Decoding restores the text whenever the encoder escapes `%`, as both encoders do. In UTF-8 the
byte `%` occurs only in the character `%`. -/
theorem decode_encode (escaped : List Byte → Bool) (text : List (List Byte))
    (h : ∀ char ∈ text, escaped char = false → (37 : Byte) ∉ char) :
    decode (encode escaped text) = text.flatten := by
  induction text with
  | nil => simp [encode, decode, escape]
  | cons char rest ih =>
    have hrest := ih fun c hc => h c (by simp [hc])
    simp only [encode] at hrest
    simp only [encode, List.flatMap_cons, List.flatten_cons]
    split
    . rw [decode_escaped_char, hrest]
    . next hplain =>
      rw [decode_plain_char _ _ (h char (by simp) (by simpa using hplain)), hrest]

/-- Space, tab, line feed, carriage return and `=`, which split a control line into fields. -/
def separators : List Byte := [32, 9, 10, 13, 61]

set_option maxRecDepth 4096 in
theorem percent_has_no_separator :
    ∀ b : Byte, (percent b).all (fun o => !separators.contains o) = true := by
  decide

/-- A separator reaches the line only inside a character the encoder left as it is, so a value
cannot forge another field or line when the encoder escapes the separators. -/
theorem encode_has_no_separator (escaped : List Byte → Bool) (text : List (List Byte))
    (h : ∀ char ∈ text, escaped char = false → ∀ b ∈ char, b ∉ separators) :
    ∀ b ∈ encode escaped text, b ∉ separators := by
  intro b hb
  obtain ⟨char, hchar, hb⟩ := List.mem_flatMap.mp hb
  split at hb
  . obtain ⟨c, _, hc⟩ := List.mem_flatMap.mp hb
    simpa using List.all_eq_true.mp (percent_has_no_separator c) b hc
  . next hplain => exact h char hchar (by simpa using hplain) b hb

end ControlLine
