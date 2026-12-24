/-!
# URLs in the `/json/new` request line

A model of `encode_new_target_url` in `src/cdp/page.rs`, byte by byte.
-/

namespace TargetUrl

abbrev Byte := Fin 256

/-- The digits of `{:02X}`. -/
def hexDigit (n : Fin 16) : Byte :=
  if h : n.val < 10 then ⟨48 + n.val, by omega⟩ else ⟨55 + n.val, by omega⟩

def percent (b : Byte) : List Byte :=
  [37, hexDigit ⟨b.val / 16, by omega⟩, hexDigit ⟨b.val % 16, by omega⟩]

/-- Bytes that would end or split the request line, start a fragment or be invalid in a URL:
controls, space, `"`, `#`, `<`, `>` and everything outside printable ASCII. -/
def breaks (b : Byte) : Bool :=
  b.val ≤ 0x20 || b.val = 0x22 || b.val = 0x23 || b.val = 0x3C || b.val = 0x3E || 0x7F ≤ b.val

def encodeByte (b : Byte) : List Byte := if breaks b then percent b else [b]

def encode (url : List Byte) : List Byte := url.flatMap encodeByte

set_option maxRecDepth 4096 in
theorem encodeByte_safe : ∀ b : Byte, (encodeByte b).all (fun o => !breaks o) = true := by
  decide

/-- The encoded URL has no byte that breaks the request line. -/
theorem encode_safe (url : List Byte) : ∀ o ∈ encode url, breaks o = false := by
  intro o ho
  obtain ⟨b, _, hb⟩ := List.mem_flatMap.mp ho
  simpa using List.all_eq_true.mp (encodeByte_safe b) o hb

/-- A URL without such bytes, its `%` escapes, `?` and `&` included, stays as it is. -/
theorem encode_of_safe (url : List Byte) (h : ∀ b ∈ url, breaks b = false) : encode url = url := by
  induction url with
  | nil => rfl
  | cons b rest ih =>
    have hb : breaks b = false := h b (by simp)
    have hrest : encode rest = rest := ih fun x hx => h x (by simp [hx])
    simp only [encode] at hrest
    simp [encode, encodeByte, hb, hrest]

/-- Encoding twice is encoding once. -/
theorem encode_idempotent (url : List Byte) : encode (encode url) = encode url :=
  encode_of_safe _ (encode_safe url)

end TargetUrl
