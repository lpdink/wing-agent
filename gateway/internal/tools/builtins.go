package tools

import (
	"encoding/json"
	"sync"
)

type builtinState struct {
	fileSlot chan struct{}
	todoMu   sync.Mutex
	todos    map[string][]todoItem
}

// InstallBuiltins installs the nine product tools and creates the state owned
// by this catalog. Invoke once when assembling a gateway runtime.
func InstallBuiltins(registry *Registry) error {
	state := &builtinState{fileSlot: make(chan struct{}, 1), todos: make(map[string][]todoItem)}
	definitions := []struct {
		spec    Spec
		handler Handler
	}{
		{Spec{Name: "AskUserQuestion", Description: "Ask the user one or more multiple-choice questions and wait for answers.\n" +
			"\n" +
			"Use this tool when you need user input during execution:\n" +
			"- Uncertain technical decisions\n" +
			"- Conflicts with previous instructions\n" +
			"- Need for requirement clarification\n" +
			"- Presenting options for the user to choose\n" +
			"\n" +
			"Each question has a short `header` (rendered as the question tab), the\n" +
			"full `question` text, and up to 4 `options` (each with a `label` and an\n" +
			"optional `description`). Set `multiSelect=true` to let the user pick\n" +
			"several options. Do NOT add options like \"Type Something\", \"Submit\" or\n" +
			"\"Cancel\" — the UI always offers a free-form row and a final\n" +
			"submit/cancel step by itself.\n" +
			"\n" +
			"The user's answers come back as text, one line per question in the order\n" +
			"asked; the panel's `header: ` prefix is stripped. Multi-select answers\n" +
			"list the chosen labels separated by commas. Questions the user left\n" +
			"unanswered come back as `(user did not answer)`. If the user cancels, the\n" +
			"result is \"User cancelled the questions. Proceed with your best judgment.\"\n" +
			"\n" +
			"Args:\n" +
			"    questions: 1-4 questions. Each has an id, a short header, the question\n" +
			"        text, optional 2-4 options, and an optional multiSelect flag.\n" +
			"\n" +
			"Returns:\n" +
			"    The user's answers, one line per question in the order asked.", Params: []Param{
			{Name: "questions", Type: "array", Description: "1-4 questions to show the user. Prefer 1 and never exceed 4. The UI already offers a free-form 'Type Something' row and a final submit/cancel step — do not add options like 'Type Something', 'Submit' or 'Cancel' yourself.", Items: json.RawMessage(`{
  "type": "object",
  "properties": {
    "id": {
      "type": "string",
      "description": "Stable identifier (snake_case) for mapping answers."
    },
    "header": {
      "type": "string",
      "description": "Very short label (at most 12 chars) shown as the question tab."
    },
    "question": {
      "type": "string",
      "description": "The full question to ask the user."
    },
    "multiSelect": {
      "type": "boolean",
      "description": "true = the user may pick several options.",
      "default": false
    },
    "options": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {
          "label": {
            "type": "string",
            "description": "Option text shown to the user."
          },
          "description": {
            "type": "string",
            "description": "Optional short explanation rendered under the label."
          }
        },
        "required": [
          "label"
        ]
      },
      "description": "2-4 options; each has a label and an optional description. Omit for a free-form-only question."
    }
  },
  "required": [
    "id",
    "header",
    "question"
  ]
}`)},
		}}, askUser},
		{Spec{Name: "Bash", Description: "Execute a shell command.\n" +
			"\n" +
			"Executed commands see `WING_SESSION_ID` and, when available, the batch's\n" +
			"`WING_MODEL_NAME` and `WING_WORKSPACE`.\n" +
			"\n" +
			"Args:\n" +
			"    command: The command to execute.\n" +
			"    timeout: Maximum wait time in seconds (default 120). Pass a larger\n" +
			"        value explicitly for builds, test suites, or large directory scans.\n" +
			"\n" +
			"Returns:\n" +
			"    Command output with exit code.", Params: []Param{
			{Name: "command", Type: "string"},
			{Name: "timeout", Type: "integer", Default: json.RawMessage(`120`)},
			{Name: "description", Type: "string", Description: "简要说明本次工具调用的目的，控制在20个字以内", Default: json.RawMessage(`""`)},
		}}, bash},
		{Spec{Name: "Edit", Description: `Replace old_string with new_string. Exact match only. replace_all=True replaces all matches.

Args:
    path: Target file path.
    old_string: Exact text to find (must be unique in file unless replace_all=True).
    new_string: Replacement text.
    replace_all: Replace all matches instead of requiring uniqueness.

Returns:
    Success with location and stats, or concise error with hints.`, Params: []Param{
			{Name: "path", Type: "string"},
			{Name: "old_string", Type: "string"},
			{Name: "new_string", Type: "string"},
			{Name: "replace_all", Type: "boolean", Default: json.RawMessage(`false`)},
		}}, state.edit},
		{Spec{Name: "Glob", Description: `Find files matching glob pattern.

Supports glob patterns like "**/*.py" or "src/**/*.ts".
Returns matching file paths sorted by modification time (newest first).

Args:
    pattern: The glob pattern to match files against (e.g., "**/*.py").
    path: The directory to search in. Defaults to current directory.
    respect_gitignore: Whether to respect ignore rules (.gitignore, .ignore, etc).
        Only effective in git repositories. Defaults to True.

Returns:
    List of matching file paths, one per line.`, Params: []Param{
			{Name: "pattern", Type: "string"},
			{Name: "path", Type: "string", Default: json.RawMessage(`"."`)},
			{Name: "respect_gitignore", Type: "boolean", Default: json.RawMessage(`true`)},
		}}, globFiles},
		{Spec{Name: "Grep", Description: `Search file contents with regex pattern.

Args:
    pattern: The regular expression pattern to search for.
    path: Directory or file to search in. Defaults to current directory.
    glob: Glob pattern to filter files (e.g., "*.py", "*.ts"). Ignored if path is a file.
    output_mode: "files_with_matches" (default), "content", or "count".
    i: Case insensitive search.
    head_limit: Max results to return (default 100).
    respect_gitignore: Whether to respect ignore rules (.gitignore, .ignore, etc).
        Only effective in git repositories. Defaults to True.
    context: Number of lines to show before and after each match.
        Only works with output_mode="content". Default is 0.

Returns:
    - files_with_matches: file paths containing the pattern
    - content: file:line content for each match (with context if specified)
    - count: file path and match count`, Params: []Param{
			{Name: "pattern", Type: "string"},
			{Name: "path", Type: "string", Default: json.RawMessage(`"."`)},
			{Name: "glob", Type: "string", Default: json.RawMessage(`"*"`)},
			{Name: "output_mode", Type: "string", Default: json.RawMessage(`"files_with_matches"`)},
			{Name: "i", Type: "boolean", Default: json.RawMessage(`false`)},
			{Name: "head_limit", Type: "integer", Default: json.RawMessage(`100`)},
			{Name: "respect_gitignore", Type: "boolean", Default: json.RawMessage(`true`)},
			{Name: "context", Type: "integer", Default: json.RawMessage(`0`)},
		}}, grepFiles},
		{Spec{Name: "Read", Description: `Read file segment.

Args:
    path: File to read.
    offset: Line number to start from (1-based). Negative counts from end (-1 = last line).
    limit: Number of lines to read (capped at 2000).
    line_numbers: Prefix each line with its line number.

Returns:
    [file: PATH | lines START-END/TOTAL | ENCODING | mtime MTIME]
    Content...
    [... N more lines]  # if truncated

Files larger than 64 MiB are refused (use sed or Grep for a slice instead); a
single line longer than 1 MiB is cut in place and marked
` + "`… [line truncated: +N chars over MAX_LINE_BYTES]`" + ` (line count and TOTAL are
unaffected). Result-level truncation still applies on top: a reply over the
tool-result budget is reduced to head + tail with the full text saved to a
temp file. Only the requested window is held in memory, and the scan runs off
the event loop.

Errors: "read_file: PATH: No such file|Is a directory|Permission denied|Not a regular file|Binary file"`, Params: []Param{
			{Name: "path", Type: "string"},
			{Name: "offset", Type: "integer", Default: json.RawMessage(`1`)},
			{Name: "limit", Type: "integer", Default: json.RawMessage(`2000`)},
			{Name: "line_numbers", Type: "boolean", Default: json.RawMessage(`false`)},
		}}, readFile},
		{Spec{Name: "ReadImage", Description: "Read an image file and attach it to the conversation so you can see it.\n" +
			"\n" +
			"Supports PNG, JPEG, WebP and GIF (detected by file content, not by the\n" +
			"file extension). The image bytes are stored in the session media store;\n" +
			"this tool returns a one-line text envelope instead of the bytes.\n" +
			"\n" +
			"Args:\n" +
			"    path: Image file path (relative paths resolve against the workspace).\n" +
			"\n" +
			"Returns:\n" +
			"    A single-line envelope `[image: PATH | FORMAT WxH | SIZE | id ID | mtime MTIME]`\n" +
			"    with the image attached.", Params: []Param{
			{Name: "path", Type: "string"},
		}}, readImage},
		{Spec{Name: "TodoWrite", Description: "Update the todo list for the current session. Use proactively for complex multi-step tasks (3+ steps). Rules: keep exactly ONE task as in_progress at a time; mark completed IMMEDIATELY after finishing; remove irrelevant tasks; provide content (imperative) and optionally activeForm (present continuous).", Params: []Param{
			{Name: "todos", Type: "array", Description: "The updated todo list (replaces the entire previous list)", Items: json.RawMessage(`{
  "type": "object",
  "properties": {
    "content": {
      "type": "string",
      "description": "Task description in imperative form (e.g. 'Run tests')"
    },
    "status": {
      "type": "string",
      "enum": [
        "pending",
        "in_progress",
        "completed"
      ],
      "description": "Task state: pending = not started, in_progress = currently working, completed = done"
    },
    "activeForm": {
      "type": "string",
      "description": "Present continuous form (e.g. 'Running tests'). Optional — defaults to content if omitted."
    }
  },
  "required": [
    "content",
    "status"
  ]
}`)},
		}}, state.todo},
		{Spec{Name: "Write", Description: `Write content to file (overwrite).

Args:
    path: Target file path.
    content: Content to write.

Returns:
    Success with stats, or error message.`, Params: []Param{
			{Name: "path", Type: "string"},
			{Name: "content", Type: "string"},
		}}, state.write},
	}
	bindings := make([]Binding, 0, len(definitions))
	for _, definition := range definitions {
		binding, err := newBinding(DefaultNamespace, definition.spec, definition.handler)
		if err != nil {
			return err
		}
		bindings = append(bindings, binding)
	}
	registry.mu.Lock()
	defer registry.mu.Unlock()
	if err := registry.registerLocked(DefaultNamespace, bindings); err != nil {
		return err
	}
	registry.builtins = state
	return nil
}
