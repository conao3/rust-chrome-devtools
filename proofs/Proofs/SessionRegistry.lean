/-!
# Snapshot uid isolation

A model of the uid tokens in `src/router/session.rs`. A token `u:<session>:<epoch>:<uid>` is a
structure here, so the parsing of its text is outside the model. Epochs are natural numbers; the
daemon counts them in a `u64`, which does not wrap within the life of a session.
-/

namespace SessionRegistry

structure Token where
  session : String
  epoch : Nat
  uid : String
  deriving DecidableEq

structure Session where
  shortId : String
  page : Option Nat
  epoch : Nat
  /-- The raw uids of the latest snapshot and the page it was taken on. -/
  snapshot : Option (Nat × List String)

/-- `record_snapshot_uids` -/
def recordSnapshot (s : Session) (page : Nat) (uids : List String) : Session :=
  { s with epoch := s.epoch + 1, snapshot := some (page, uids) }

/-- `set_page` -/
def setPage (s : Session) (page : Nat) : Session :=
  if s.page = some page then s
  else { s with page := some page, epoch := s.epoch + 1, snapshot := none }

/-- `clear_page` -/
def clearPage (s : Session) : Session :=
  { s with page := none, epoch := s.epoch + 1, snapshot := none }

/-- The token the daemon hands out for a raw uid of the latest snapshot. -/
def token (s : Session) (uid : String) : Token := ⟨s.shortId, s.epoch, uid⟩

/-- `translate_uid_token` -/
def translate (s : Session) (page : Nat) (t : Token) : Option String :=
  if t.session = s.shortId ∧ t.epoch = s.epoch then
    match s.snapshot with
    | some (p, uids) => if p = page ∧ t.uid ∈ uids then some t.uid else none
    | none => none
  else none

/-- A uid of the latest snapshot translates back to itself on the page of the snapshot. -/
theorem translate_token (s : Session) (page : Nat) (uids : List String) (uid : String)
    (h : uid ∈ uids) :
    translate (recordSnapshot s page uids) page (token (recordSnapshot s page uids) uid)
      = some uid := by
  simp [translate, token, recordSnapshot, h]

/-- Every accepted token carries the session, the current epoch and a uid of the snapshot that was
taken on this page. -/
theorem translate_sound {s : Session} {page : Nat} {t : Token} {uid : String}
    (h : translate s page t = some uid) :
    t = token s uid ∧ ∃ uids, s.snapshot = some (page, uids) ∧ uid ∈ uids := by
  unfold translate at h
  split at h
  . next hs =>
    split at h
    . next p uids hsnap =>
      split at h
      . next hp =>
        cases h
        obtain ⟨rfl, hmem⟩ := hp
        refine ⟨?_, uids, hsnap, hmem⟩
        cases t
        simp_all [token]
      . cases h
    . cases h
  . cases h

/-- A token of another session is refused. -/
theorem other_session_refused (s other : Session) (page : Nat) (uid : String)
    (h : other.shortId ≠ s.shortId) : translate s page (token other uid) = none := by
  simp [translate, token, h]

/-- The operations that change a session. -/
inductive Change : Session → Session → Prop
  | recordSnapshot (s : Session) (page : Nat) (uids : List String) :
      Change s (recordSnapshot s page uids)
  | setPage (s : Session) (page : Nat) (moved : s.page ≠ some page) : Change s (setPage s page)
  | clearPage (s : Session) : Change s (clearPage s)

inductive Changes : Session → Session → Prop
  | one {s t : Session} : Change s t → Changes s t
  | more {s t u : Session} : Changes s t → Change t u → Changes s u

theorem Change.epoch_lt {s t : Session} (h : Change s t) : s.epoch < t.epoch := by
  cases h with
  | recordSnapshot => simp [SessionRegistry.recordSnapshot]
  | setPage _ moved => simp [SessionRegistry.setPage, moved]
  | clearPage => simp [SessionRegistry.clearPage]

theorem Changes.epoch_lt {s t : Session} (h : Changes s t) : s.epoch < t.epoch := by
  induction h with
  | one h => exact h.epoch_lt
  | more _ h ih => exact Nat.lt_trans ih h.epoch_lt

/-- After a new snapshot, a move to another page or the loss of the page, however many follow, a
token from before is refused. -/
theorem stale_token_refused {s t : Session} (h : Changes s t) (page : Nat) (uid : String) :
    translate t page (token s uid) = none := by
  have := h.epoch_lt
  have : s.epoch ≠ t.epoch := by omega
  simp [translate, token, this]

/-- Selecting the page the session is already on keeps its tokens. -/
theorem same_page_keeps_session (s : Session) (page : Nat) (h : s.page = some page) :
    setPage s page = s := by
  simp [setPage, h]

end SessionRegistry
