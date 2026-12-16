use nanocode_tui::keybindings::{Binding, Section};

const fn key(keys: &'static str, action: &'static str) -> Binding {
    Binding { keys, action }
}

pub const SECTIONS: [Section; 8] = [
    Section {
        title: "Control",
        bindings: &[
            key(
                "esc esc",
                "interrupt the running turn or focused subagent; changes and commands that ran stay",
            ),
            key(
                "ctrl+c",
                "clear the draft; with an empty draft, stop what is running",
            ),
            key(
                "ctrl+c ctrl+c",
                "exit (the footer shows press ctrl+c again to exit for 3 seconds)",
            ),
            key(
                "ctrl+d",
                "exit when the draft is empty and nothing runs; otherwise delete forward",
            ),
            key("ctrl+z", "suspend to the shell; fg resumes"),
            key(
                "ctrl+o",
                "open or close full detail; esc and ctrl+c close it too",
            ),
            key("alt+o", "cycle tool output: collapsed → beautified → raw"),
            key(
                "ctrl+x · ↓ on empty prompt",
                "agent list: switch to a subagent or the main thread; ctrl+x again goes back",
            ),
            key(
                "ctrl+p",
                "model picker, keeping the draft; ctrl+p again closes it",
            ),
            key(
                "ctrl+t",
                "cycle the model's reasoning effort through its levels",
            ),
            key("ctrl+s · /thinking", "thinking dial"),
            key(
                "cmd+r",
                "saved sessions (/resume); send or clear the draft first",
            ),
            key("ctrl+l", "redraw the screen"),
            key("F1 · /keys", "this help; /help browses every command"),
        ],
    },
    Section {
        title: "Write a prompt",
        bindings: &[
            key("enter", "send; while a turn runs, steer it"),
            key("tab", "queue a follow-up for after the running turn"),
            key(
                "enter on empty prompt",
                "steer the latest queued message into the running turn",
            ),
            key(
                "↑ on empty prompt",
                "bring back a steer that waits for a running tool, to edit it",
            ),
            key(
                "tab · alt+u · alt+↑ on empty prompt",
                "take back the latest queued or steer message",
            ),
            key("shift+enter · alt+enter · ctrl+j", "insert a newline"),
            key(
                "\\ then enter",
                "replace the backslash with a newline, in every terminal",
            ),
            key(
                "↑ / ↓",
                "move between lines; on the first or last, go to the draft's start or end, then browse earlier prompts",
            ),
            key("ctrl+n", "show the next prompt in the history"),
            key(
                "@",
                "choose a file or folder; tab opens a folder, enter includes it",
            ),
            key("/", "browse commands; tab completes, enter runs"),
            key("$", "choose a skill"),
            key("!command", "run a shell command locally"),
            key("ctrl+v", "attach an image from the clipboard"),
            key("ctrl+r", "recent prompts"),
            key("ctrl+g", "edit the prompt in $EDITOR"),
            key(
                "esc esc",
                "clear the draft while idle (the footer shows esc again to clear)",
            ),
            key("alt+z", "restore the draft ctrl+c or esc esc cleared"),
            key(
                "esc esc on empty prompt",
                "rewind: fork the session before an earlier prompt and edit it",
            ),
        ],
    },
    Section {
        title: "Move the cursor",
        bindings: &[
            key("← / → · ctrl+b / ctrl+f", "one character"),
            key("alt+← / → · ctrl+← / → · alt+b / f", "one word"),
            key(
                "home / end · ctrl+a / ctrl+e · cmd+← / →",
                "start or end of the line",
            ),
            key(
                "alt+↑ / alt+↓",
                "previous or next paragraph (a blank line separates them)",
            ),
            key(
                "ctrl+home / ctrl+end · cmd+↑ / ↓",
                "start or end of the draft",
            ),
            key("pgup / pgdn", "a page through a draft taller than its box"),
        ],
    },
    Section {
        title: "Select and undo",
        bindings: &[
            key(
                "shift+movement",
                "select, such as shift+← or shift+alt+→; typing replaces the selection",
            ),
            key("cmd+a", "select the whole draft"),
            key("cmd+c", "copy the selection"),
            key("cmd+x", "cut the selection"),
            key("esc", "drop the selection"),
            key("cmd+z · ctrl+_", "undo"),
            key("cmd+shift+z", "redo"),
        ],
    },
    Section {
        title: "Delete text",
        bindings: &[
            key("backspace · ctrl+h", "the character before the cursor"),
            key("delete · ctrl+d", "the character after the cursor"),
            key(
                "alt+backspace · ctrl+backspace",
                "the word before the cursor",
            ),
            key("ctrl+w", "back to the previous space"),
            key(
                "alt+d · alt+delete · ctrl+delete",
                "the word after the cursor",
            ),
            key(
                "ctrl+u · cmd+backspace",
                "to the start of the line; at its start, join it to the line above",
            ),
            key("ctrl+k · cmd+delete", "to the end of the line"),
            key("ctrl+y", "paste what ctrl+w, ctrl+u or ctrl+k last deleted"),
        ],
    },
    Section {
        title: "Menus",
        bindings: &[
            key("↑ · ctrl+k · ctrl+p", "move up"),
            key("↓ · ctrl+j · ctrl+n", "move down"),
            key(
                "pgup / pgdn · home / end",
                "move a page, or to the first or last item",
            ),
            key("enter", "choose the highlighted item"),
            key("typing", "filter a list that shows a filter"),
            key(
                "tab · shift+tab",
                "next or previous group, such as the provider in /model",
            ),
            key("esc · ctrl+c", "close the list"),
        ],
    },
    Section {
        title: "Agents and panes",
        bindings: &[
            key(
                "ctrl+x · ↓ on empty prompt",
                "agent list: switch between the main thread and subagents",
            ),
            key(
                "f2",
                "focus the next subagent; past the last returns to the main thread",
            ),
            key(
                "alt+t · /agents",
                "toggle the tree of active subagents; /agents all lists finished ones too",
            ),
            key(
                "/agent #id",
                "focus a subagent, including finished ones; /agent alone returns",
            ),
            key(
                "/stop [#id|role]",
                "close a subagent and its children (not resumable); alone closes the focused one",
            ),
            key(
                "/btw [question]",
                "side pane: a forked side thread beside the chat",
            ),
            key(
                "/btw agent #id · /btw stop #id",
                "side pane: focus or close a subagent the side thread spawned",
            ),
            key(
                "shift+tab · tab · click",
                "switch chat and side pane; tab takes back queued messages first",
            ),
            key(
                "/collapse /split /close /zoom",
                "side pane: merge into its thread, open in a terminal pane, close, full width",
            ),
            key("ctrl+c ctrl+c in the side pane", "close the side pane"),
        ],
    },
    Section {
        title: "Transcript",
        bindings: &[
            key("pgup / pgdn · wheel", "scroll the transcript"),
            key(
                "ctrl+home / ctrl+end on empty prompt",
                "transcript top / follow",
            ),
            key(
                "drag",
                "select transcript rows (scrolls at the edges); release copies them, as raw markdown where whole blocks are selected",
            ),
            key("click", "open the link under the pointer"),
            key(
                "/quiet",
                "one line per reasoning step and tool call; failures keep their output",
            ),
            key("/model /thinking /fast", "harness, model, thinking, speed"),
            key("/resume · /new", "switch sessions"),
            key(
                "/theme /copy /context /skills",
                "theme, copy reply, usage, skills",
            ),
            key("/hands", "list and manage hand connections and listeners"),
        ],
    },
];
