# Messages and conversations

Compose messages and polls in rooms or threads, browse formatted messages, and
return to earlier reading positions. See [keyboard shortcuts](keyboard.md) for
navigation, text editing, and focus controls.

## Finding messages

Account-wide search can filter by joined room, exact Matrix sender ID, and
inclusive From/Through dates (UTC). Changing a filter clears the current results;
press Enter or Search to submit. Filters also apply to older encrypted history
and subsequent server pages.

Message destinations opened from reply previews, Matrix message/file links,
notifications, saved messages, global search, and pins receive a static tint and
outline for three seconds once visible. Highlight expiry does not change focus or
scroll; navigating away cancels the old marker. Restored reading positions stay
unmarked.

## Drafts and reading positions

Message and new-poll drafts, plus room/thread reading positions, survive restart.
Reading-position restoration needs available history/keys and falls back to
newest if unavailable. Attachments and unfinished message edits do not survive
restart. See [storage limits](limitations.md#conversations-and-storage).

## Attachments

Paste prefers file lists, then images, then text. Picker/paste/drop append
attachments to that conversation's draft (50 MiB each). Files send individually
in order, caption on first. Partial queue admission leaves only remaining files
staged; caption clears when its file queues. Attachments do not survive restart.

## Mentions and room links

Use [composer completion](keyboard.md#composition) to insert emoji, user mentions,
room links, or a room notification.

Partial user/room-label edits keep their target; deleting/replacing the whole label
removes it. Any alteration to a bound `@room` removes its notification identity.
Literal `@room`, code, and ordinary links do not create notifications. Room links
do not notify everyone.

## Cancelling sends

Queued or failed local echoes offer **Cancel send…**, followed by **Cancel send**
or **Keep sending**. Cancellation stops pending uploads; a message already being
sent may finish and then be removed by Matrix. Sent messages use the separate
confirmed **Delete message…** action. See [keyboard controls](keyboard.md#composition)
for confirmation keys and focus behavior.

## Code blocks

Long code blocks initially show at most 12 lines or 2 KiB, whichever limit is
reached first. The upper-right corner contains icons with hover tooltips:

| Icon | Action |
| --- | --- |
| Overlapping pages | **Copy code**: copy the entire block, including text outside the preview. |
| Download | **Save code**: choose a file for the entire block; the suggested name is `code.txt`. |
| Down/up chevron | **Expand code** / **Collapse code**; shown only when the block exceeds the preview limit. |

A translucent fade with **Expand code** at the bottom also expands a truncated
preview. Wide lines stay unwrapped: drag the horizontal scrollbar, click its
track, or use horizontal trackpad scrolling. The bar appears only when the
currently rendered code overflows; vertical scrolling stays with the conversation.

Copy/Save retain code whitespace and Unicode; hidden spoilers remain placeholders.
Controls preserve an existing text selection. Recent conversations restore
selection, expansion, and horizontal offsets when switching rooms or reopening
threads during the session, including the pinned thread original's own scroll
area. These presentation choices do not persist across app restarts.

## Markdown tables

Use pipe-table syntax in Markdown mode, then preview or send:

```markdown
| Operation | Items |
| :--- | ---: |
| `sync()` | 1024 |
```

Received HTML tables use the same grid. Cells wrap within shared column widths;
row height follows the tallest cell, headers are emphasized, and left/center/right
alignment is retained. Selecting and copying a table uses tabs between cells and
newlines between rows, including empty cells. Plain text mode keeps the source
literal. See [table limits](limitations.md#conversations-and-storage).

To change conversation typography without enlarging navigation and controls,
use Settings → General → **Message text**; see [settings](settings.md#configuration-file).

## Polls

Use the chart icon immediately to the right of emoji in a room or thread
composer to open **Create poll**. Enter a question and 2–20 distinct, nonempty
answers. Enable **Allow multiple answers** to set a selection limit and **Hide
results until the poll ends** to delay results; these options can be combined.
Defaults are single-choice with visible results.

The plus icon adds an answer, the trash icon removes one, the checkmark
creates/saves the poll, and X closes the form; hover for their action names.
Drag an answer's grip to reorder it, or use the [keyboard controls](keyboard.md#polls).
Closing retains unfinished new-poll values separately from the conversation's
message draft.

For quick text entry, type `/poll Question?` followed by 2–20 answers on separate
lines, or choose **Insert text template** from the form when the composer is
empty. Edit the template and use the normal Send shortcut. This path creates a
disclosed single-choice poll in that room or thread and requires no explicit
reply target or attachments; validation errors retain the draft.

Your open polls offer **End poll**, followed by an inline confirmation. **Keep
open** or Escape cancels it. Ending closes voting and reveals hidden results.
Use the pencil action or **Edit poll** context-menu entry to edit your own sent
poll before anyone responds or it ends. The checkmark saves changes to the
original poll; X/Escape cancels the edit and preserves other drafts. Responses
also block editing when the poll's results are hidden.
