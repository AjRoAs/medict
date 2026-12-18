# Dictation priorities

## Highest priority

1. Medical accuracy. Cover Spanish measurements, negation and laterality in
   complete and streamed text. Next, evaluate de-identified recordings with
   reviewed transcripts and count errors in quantities, units, side and
   negation separately from overall word error rate.
2. Performance. Measure alignment, model load, recording start and end of
   speech to paste separately. Report median and p95 with model, hardware,
   backend and warm or cold state. Keep recordings and transcripts out of logs.
3. Voice commands. In Spanish dictated and hybrid modes, “todo en mayúsculas”
   and “en minúsculas” apply to the next word. Test editing commands against
   accidental activation, repeated recognition and changes of focused field
   before enabling undo or replacement in other applications.

## High priority

5. Personalized learning. Track reviewed corrections and evaluate adapters on
   held-out recordings before switching.
6. Reliability. Exercise recovery from worker failure, microphone disconnects
   and prolonged dictation with the clipboard and focus changing.

## Backlog

4. Templates, field navigation and completion checks.

## Trying the current changes

- Select Spanish, enable the radiology pack and use digits for counts.
  Try “ele cinco ese uno”, “birads cuatro a”, “tirads cuatro”, “pirads
  cinco” and “lirads eme”. A following phrase such as “a los seis meses”
  keeps the preposition separate. The forms the model writes by itself
  (“L5S1”, “T12L1”, “birads 4A”) get the same notation. With synthetic
  Spanish voices Parakeet wrote the levels that way, but of the RADS names
  only “tirads” came out right (“Viraz”, “PIRAD”, “LIRAS”), with the
  radiology pack on or off. Check the names with a real voice; a profile
  replacement fixes a consistent mishearing.
- In Spanish preview mode with dictated punctuation, end the utterance
  with “Medict corrige derecha por izquierda” to replace a unique word,
  or “Medict borra la última palabra” to drop a final standalone word.
  Only the current unpasted utterance is editable. Ambiguous commands stay
  in the transcript. A custom command beginning with “Medict” disables these
  edits. Check the resulting text before using it.
- Run with `--debug`, then use `python scripts/dictation_latency.py LOGFILE`
  on a log from a single configuration. The timer starts when dictation
  stops. Both modes report transcript time. Formatting and successful
  paste return are measured in preview mode. Paste return does not measure
  when the receiving application displays the text. Each metric has its
  own sample count. The script uses the nearest rank for p95.
