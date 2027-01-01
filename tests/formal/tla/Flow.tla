-------------------------------- MODULE Flow --------------------------------
(* One direction of a flow controlled byte stream: src/vmflow.rs, where a     *)
(* receiver gives back what it has written out (CONSUMED), and the send side  *)
(* of src/h2.rs, where a peer gives a window (WINDOW_UPDATE) or ends the      *)
(* stream (RST_STREAM). A sender asleep on the condition variable looks at    *)
(* the window again only after a notification, as in Condvar::wait.           *)
(*                                                                            *)
(* ResetWithoutWake in Bugs is h2.rs before the fix: RST_STREAM forgot the    *)
(* window of the stream and did not notify.                                   *)
EXTENDS Naturals
CONSTANTS Window, Chunk, Bytes, MayReset, Bugs
VARIABLES unsent, credit, open, asleep, wire, buffer, back, delivered, done

vars == <<unsent, credit, open, asleep, wire, buffer, back, delivered, done>>
Min(a, b) == IF a < b THEN a ELSE b

Init ==
  /\ unsent = Bytes /\ credit = Window /\ open = TRUE /\ asleep = FALSE
  /\ wire = 0 /\ buffer = 0 /\ back = 0 /\ delivered = 0 /\ done = FALSE

Sleep ==
  /\ ~done /\ ~asleep /\ open /\ credit = 0 /\ unsent > 0
  /\ asleep' = TRUE
  /\ UNCHANGED <<unsent, credit, open, wire, buffer, back, delivered, done>>

Send ==
  /\ ~done /\ ~asleep /\ open /\ credit > 0 /\ unsent > 0
  /\ \E n \in 1..Min(Min(credit, Chunk), unsent) :
        unsent' = unsent - n /\ credit' = credit - n /\ wire' = wire + n
  /\ UNCHANGED <<open, asleep, buffer, back, delivered, done>>

Finish ==
  /\ ~done /\ ~asleep /\ (unsent = 0 \/ ~open)
  /\ done' = TRUE
  /\ UNCHANGED <<unsent, credit, open, asleep, wire, buffer, back, delivered>>

Arrive ==
  /\ wire > 0
  /\ \E n \in 1..wire : wire' = wire - n /\ buffer' = buffer + n
  /\ UNCHANGED <<unsent, credit, open, asleep, back, delivered, done>>

Consume ==
  /\ buffer > 0
  /\ \E n \in 1..buffer : buffer' = buffer - n /\ back' = back + n /\ delivered' = delivered + n
  /\ UNCHANGED <<unsent, credit, open, asleep, wire, done>>

Give ==
  /\ back > 0
  /\ back' = 0 /\ credit' = credit + back /\ asleep' = FALSE
  /\ UNCHANGED <<unsent, open, wire, buffer, delivered, done>>

Reset ==
  /\ MayReset /\ open
  /\ open' = FALSE
  /\ asleep' = (asleep /\ "ResetWithoutWake" \in Bugs)
  /\ wire' = 0 /\ buffer' = 0 /\ back' = 0
  /\ UNCHANGED <<unsent, credit, delivered, done>>

Next == Sleep \/ Send \/ Finish \/ Arrive \/ Consume \/ Give \/ Reset
Fair == /\ WF_vars(Sleep) /\ WF_vars(Send) /\ WF_vars(Finish)
        /\ WF_vars(Arrive) /\ WF_vars(Consume) /\ WF_vars(Give)
Spec == Init /\ [][Next]_vars /\ Fair

WindowIsKept == open => credit + wire + buffer + back = Window
Bounded == buffer <= Window
SenderEnds == <>done
AllArrives == <>(delivered = Bytes \/ ~open)
=============================================================================
