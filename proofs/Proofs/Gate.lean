/-!
# The queue gate

A model of `Gate` in `src/mcp.rs`. Each step is one critical section of the state mutex. Time is
left out: a timeout is the step `giveUp`, which may happen whenever a context request waits.
-/

namespace Gate

structure State where
  readers : Nat
  writer : Bool
  waitingWriters : Nat
  closed : Bool

def initial : State := ⟨0, false, 0, false⟩

inductive Step : State → State → Prop
  | enterPage (s : State) (hopen : s.closed = false) (hw : s.writer = false)
      (hq : s.waitingWriters = 0) : Step s { s with readers := s.readers + 1 }
  | waitContext (s : State) (hopen : s.closed = false) :
      Step s { s with waitingWriters := s.waitingWriters + 1 }
  | admitContext (s : State) (hopen : s.closed = false) (hq : 0 < s.waitingWriters)
      (hw : s.writer = false) (hr : s.readers = 0) :
      Step s { s with waitingWriters := s.waitingWriters - 1, writer := true }
  | giveUp (s : State) (hq : 0 < s.waitingWriters) :
      Step s { s with waitingWriters := s.waitingWriters - 1 }
  | leavePage (s : State) (hr : 0 < s.readers) : Step s { s with readers := s.readers - 1 }
  | leaveContext (s : State) (hw : s.writer = true) : Step s { s with writer := false }
  | close (s : State) : Step s { s with closed := true }

inductive Reachable : State → Prop
  | initial : Reachable initial
  | step {s t : State} : Reachable s → Step s t → Reachable t

/-- A context request never runs together with a page request. -/
theorem exclusion {s : State} (h : Reachable s) : s.writer = true → s.readers = 0 := by
  induction h with
  | initial => intro hw; cases hw
  | step _ hstep ih =>
    cases hstep with
    | enterPage _ hw _ => intro h; simp_all
    | waitContext _ => exact ih
    | admitContext _ _ _ hr => intro _; exact hr
    | giveUp _ => exact ih
    | leavePage hr => intro h; have := ih h; omega
    | leaveContext _ => intro h; cases h
    | close => exact ih

/-- A context request is admitted only while no other context request runs. -/
theorem admission_is_exclusive {s t : State} (h : Step s t) (before : s.writer = false)
    (after : t.writer = true) : s.readers = 0 ∧ t.readers = 0 := by
  cases h <;> simp_all

/-- The requests that hold a ticket. -/
def holders (s : State) : Nat := s.readers + s.writer.toNat

/-- Nobody blocks forever on an idle gate: without holders, a waiting context request is
admissible, and without waiting context requests a page request is. -/
theorem idle_gate_admits {s : State} (hopen : s.closed = false) (idle : holders s = 0) :
    (0 < s.waitingWriters → ∃ t, Step s t ∧ t.writer = true) ∧
    (s.waitingWriters = 0 → ∃ t, Step s t ∧ t.readers = 1) := by
  have hr : s.readers = 0 := by unfold holders at idle; omega
  have hw : s.writer = false := by
    cases h : s.writer with
    | false => rfl
    | true => simp [holders, h] at idle
  constructor
  . intro hq
    exact ⟨_, .admitContext s hopen hq hw hr, rfl⟩
  . intro hq
    exact ⟨_, .enterPage s hopen hw hq, by simp [hr]⟩

/-- While holders remain, one of them can leave, and that brings the gate closer to idle. -/
theorem holders_can_leave {s : State} (busy : 0 < holders s) :
    ∃ t, Step s t ∧ holders t < holders s ∧ t.waitingWriters = s.waitingWriters := by
  by_cases hr : 0 < s.readers
  . exact ⟨_, .leavePage s hr, by simp only [holders]; omega, rfl⟩
  . cases hw : s.writer with
    | false => simp [holders, hw] at busy; omega
    | true => exact ⟨_, .leaveContext s hw, by simp [holders, hw], rfl⟩

/-- Later page requests do not overtake a waiting context request: while one waits, only the
admission of a context request adds a holder. -/
theorem no_overtaking {s t : State} (h : Step s t) (hq : 0 < s.waitingWriters)
    (more : holders s < holders t) : t.writer = true ∧ s.writer = false := by
  cases h with
  | enterPage _ _ hq' => omega
  | waitContext _ => simp [holders] at more
  | admitContext _ _ hw _ => exact ⟨rfl, hw⟩
  | giveUp _ => simp [holders] at more
  | leavePage _ => simp only [holders] at more; omega
  | leaveContext hw => simp [holders, hw] at more; omega
  | close => simp [holders] at more

inductive Steps : State → State → Prop
  | refl (s : State) : Steps s s
  | head {s t u : State} : Step s t → Steps t u → Steps s u

/-- From every open state in which a context request waits, the gate can admit one. -/
theorem waiting_context_can_run (s : State) (hopen : s.closed = false)
    (hq : 0 < s.waitingWriters) : ∃ t, Steps s t ∧ t.writer = true := by
  by_cases hr : 0 < s.readers
  . have ⟨t, steps, ht⟩ :=
      waiting_context_can_run { s with readers := s.readers - 1 } hopen hq
    exact ⟨t, .head (.leavePage s hr) steps, ht⟩
  . cases hw : s.writer with
    | true => exact ⟨s, .refl s, hw⟩
    | false => exact ⟨_, .head (.admitContext s hopen hq hw (by omega)) (.refl _), rfl⟩
termination_by s.readers
decreasing_by simp_wf; omega

end Gate
