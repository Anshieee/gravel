# Making a content fixture in T3 Code

The transcript does not read from `projection_thread_messages` or
`orchestration_v2_projection_messages`. Writing rows there changes nothing, and
this cost a night of chasing a code fence that would never appear.

What actually works:

1. Copy a seeded profile and edit `orchestration_events.payload_json` in
   `<profile>/t3home/userdata/statev2.sqlite`. That event log is the source the
   transcript is projected from. Rewrite the message text inside the JSON
   payload, keeping the rest of the payload intact.
2. Delete `<profile>/cfg/t3code-v2/IndexedDB`. The renderer caches the thread in
   IndexedDB and will keep showing the old text otherwise, even though the
   database already holds the new text.
3. Launch, open the thread, capture.

`/tmp/t3ref/prep8.py` does both steps for a given message text; `shot7.py`
launches, opens the thread, captures collapsed, clicks the show-more label and
captures expanded. Both kill stale T3 processes first: a second launch on a
running instance reuses the old window and every capture comes back identical,
which looks exactly like an edit that did not apply.
