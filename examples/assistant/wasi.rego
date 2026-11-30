package assistant

# Normalization: each raw WASI or component call becomes one request with an action.

request := normalize(input.event)

normalize(event) := {
	"caller": event.caller,
	"action": open_action(event),
	"path": event.arguments[2],
	"replaces": truncates(event),
} if {
	open_at(event)
} else := {"caller": event.caller, "action": "fs.write", "path": path, "replaces": false} if {
	path := handle_write_path(event)
}
else := {"caller": event.caller, "action": "fs.write", "path": event.arguments[2], "replaces": false} if set_times_at(event)
else := {"caller": event.caller, "action": "fs.list", "path": event.arguments[1]} if read_directory(event)
else := {"caller": event.caller, "action": "fs.stat", "path": stat_path(event)} if filesystem_stat(event)
else := {"caller": event.caller, "action": "fs.delete", "path": event.arguments[1]} if delete_at(event)
else := {"caller": event.caller, "action": "fs.rename", "path": event.arguments[1], "to": event.arguments[3]} if rename_at(event)
else := {"caller": event.caller, "action": "fs.link", "path": event.arguments[2], "to": event.arguments[4]} if link_at(event)
else := {"caller": event.caller, "action": "fs.link", "path": event.arguments[1], "to": event.arguments[2]} if symlink_at(event)
else := {"caller": event.caller, "action": "fs.mkdir", "path": event.arguments[1]} if create_directory_at(event)
else := {"caller": event.caller, "action": "http.request", "method": lower(event.arguments[1]), "host": event.arguments[3], "url": sprintf("%s://%s%s", [lower(event.arguments[2]), event.arguments[3], event.arguments[4]])} if http_send(event)
else := {"caller": event.caller, "action": "env.read"} if get_environment(event)
else := tool_call(event) if startswith(event.interface, "example:assistant/")
else := {"caller": event.caller, "action": "plumbing"} if plumbing(event)
else := {"caller": event.caller, "action": "other", "call": call_name(event)}

open_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.open-at"
}

read_directory(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.read-directory"
}

filesystem_stat(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function in {
		"[method]descriptor.stat",
		"[method]descriptor.stat-at",
		"[method]descriptor.metadata-hash",
		"[method]descriptor.metadata-hash-at",
		"[method]descriptor.readlink-at",
		"[method]descriptor.is-same-object",
	}
}

stat_path(event) := event.arguments[2] if event.function in {
	"[method]descriptor.stat-at",
	"[method]descriptor.metadata-hash-at",
	"[method]descriptor.is-same-object",
}
else := event.arguments[1]

delete_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function in {
		"[method]descriptor.unlink-file-at",
		"[method]descriptor.remove-directory-at",
	}
}

create_directory_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.create-directory-at"
}

handle_write_path(event) := event.arguments[2] if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.set-size"
} else := event.arguments[3] if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.set-times"
}

set_times_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.set-times-at"
}

rename_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.rename-at"
}

link_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.link-at"
}

symlink_at(event) if {
	event.interface == "wasi:filesystem/types@0.3.0"
	event.function == "[method]descriptor.symlink-at"
}

tool_call(event) := {
	"caller": event.caller,
	"action": "tool.call",
	"tool": sprintf("%s.%s", [event.callee, event.function]),
	"callee": event.callee,
	"arguments": event.arguments,
}

open_action(event) := "fs.read-write" if {
	changes_on_open(event)
	reads_on_open(event)
}
else := "fs.write" if changes_on_open(event)
else := "fs.list" if directory_open(event)
else := "fs.read"

changes_on_open(event) if "write" in descriptor_flags(event)
changes_on_open(event) if "create" in open_flags(event)
changes_on_open(event) if "truncate" in open_flags(event)

reads_on_open(event) if {
	"read" in descriptor_flags(event)
	not directory_open(event)
}

directory_open(event) if "directory" in open_flags(event)

truncates(event) := "truncate" in open_flags(event)

open_flags(event) := flag_set(event.arguments[3])

descriptor_flags(event) := flag_set(event.arguments[4])

http_send(event) if {
	event.interface == "wasi:http/client@0.3.0"
	event.function == "send"
}

get_environment(event) if call_name(event) == "wasi:cli/environment@0.3.0.get-environment"

plumbing(event) if call_name(event) in plumbing_calls

plumbing_calls := {
	"wasi:clocks/monotonic-clock@0.3.0.get-resolution",
	"wasi:clocks/monotonic-clock@0.3.0.now",
	"wasi:clocks/monotonic-clock@0.3.0.wait-for",
	"wasi:clocks/monotonic-clock@0.3.0.wait-until",
	"wasi:clocks/system-clock@0.3.0.get-resolution",
	"wasi:clocks/system-clock@0.3.0.now",
	"wasi:filesystem/preopens@0.3.0.get-directories",
	"wasi:filesystem/types@0.3.0.[drop]descriptor",
	"wasi:filesystem/types@0.3.0.[method]descriptor.read-via-stream",
	"wasi:filesystem/types@0.3.0.[method]descriptor.write-via-stream",
	"wasi:http/types@0.3.0.[constructor]fields",
	"wasi:http/types@0.3.0.[constructor]request-options",
	"wasi:http/types@0.3.0.[drop]fields",
	"wasi:http/types@0.3.0.[drop]request",
	"wasi:http/types@0.3.0.[drop]request-options",
	"wasi:http/types@0.3.0.[drop]response",
	"wasi:http/types@0.3.0.[method]fields.append",
	"wasi:http/types@0.3.0.[method]request-options.set-between-bytes-timeout",
	"wasi:http/types@0.3.0.[method]request-options.set-connect-timeout",
	"wasi:http/types@0.3.0.[method]request-options.set-first-byte-timeout",
	"wasi:http/types@0.3.0.[method]request.set-authority",
	"wasi:http/types@0.3.0.[method]request.set-method",
	"wasi:http/types@0.3.0.[method]request.set-path-with-query",
	"wasi:http/types@0.3.0.[method]request.set-scheme",
	"wasi:http/types@0.3.0.[method]response.get-status-code",
	"wasi:http/types@0.3.0.[static]request.new",
	"wasi:http/types@0.3.0.[static]response.consume-body",
	"wasi:random/insecure-seed@0.3.0.get-insecure-seed",
	"wasi:random/insecure@0.3.0.get-insecure-random-bytes",
	"wasi:random/insecure@0.3.0.get-insecure-random-u64",
	"wasi:random/random@0.3.0.get-random-bytes",
	"wasi:random/random@0.3.0.get-random-u64",
}

flag_set(flags) := {flag | some flag in split(trim(flags, "{}"), ", "); flag != ""}

call_name(event) := sprintf("%s.%s", [event.interface, event.function])
