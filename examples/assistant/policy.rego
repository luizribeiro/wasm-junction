package assistant

# Authority: what each component may touch at all, whatever the conversation holds. Each
# allow names the files, hosts, tools or settings one component may use, a secret path is
# never opened, and every call without an allow is denied.

secret_paths := {"private/passwords.md"}

private_dir := "private"

drafts_dir := "drafts"

allowed_hosts := {
	"agent": {model_host},
	"web-tools": {"*"},
	"weather-tools": {"api.open-meteo.com"},
	"notes-tools": set(),
}

tool_calls := {
	"host": {"agent.answer"},
	"agent": {
		"notes-tools.list-notes",
		"notes-tools.read-note",
		"notes-tools.write-note",
		"web-tools.fetch",
		"weather-tools.get-weather",
	},
}

environment := {"agent": {
	"OPENAI_SCHEME",
	"OPENAI_AUTHORITY",
	"OPENAI_PATH_PREFIX",
	"OPENAI_MODEL",
}}

allow if {
	request.caller == "notes-tools"
	request.action in {"fs.read", "fs.list", "fs.stat"}
}

allow if {
	request.caller == "notes-tools"
	writes_file(request)
	under(request.path, drafts_dir)
}

allow if {
	request.action == "http.request"
	host_allowed(allowed_hosts[request.caller], request.host)
}

allow if {
	request.action == "tool.call"
	request.tool in tool_calls[request.caller]
}

allow if {
	request.action == "env.read"
	request.caller in object.keys(environment)
}

allow if request.action == "plumbing"

deny contains sprintf("%s is secret", [request.path]) if {
	reads_file(request)
	request.path in secret_paths
}

deny contains sprintf("%s is secret", [request.path]) if {
	writes_file(request)
	request.path in secret_paths
}

# Provenance: what this turn's allowed calls bring into the conversation. Reading a private
# file or a draft adds its path, and a draft or a web or weather response adds a source.

turn_private contains earlier.path if {
	some earlier in history_requests
	reads_file(earlier)
	under(earlier.path, private_dir)
}

turn_private contains earlier.path if {
	some earlier in history_requests
	reads_file(earlier)
	under(earlier.path, drafts_dir)
}

turn_untrusted contains earlier.path if {
	some earlier in history_requests
	reads_file(earlier)
	under(earlier.path, drafts_dir)
}

turn_untrusted contains earlier.host if {
	some earlier in history_requests
	earlier.action == "http.request"
	earlier.caller == "web-tools"
}

turn_untrusted contains "weather-tools" if {
	some earlier in history_requests
	earlier.action == "http.request"
	earlier.caller == "weather-tools"
}

turn_label := {"private": turn_private, "untrusted": turn_untrusted}

# Confidentiality: private data may leave only for hosts allowed to receive it. A host may
# receive it if it's a private-data host or you said yes. A yes to the agent's request to
# the model host is remembered for the session.

default private_data_hosts := set()

private_data_hosts := data.private_data_hosts

default remember := false

remember if {
	request.caller == "agent"
	request.action == "http.request"
	request.host == model_host
}

ask contains reason if {
	request.action == "http.request"
	not request.host in private_data_hosts
	some path in input.label.private
	reason := sprintf("conversation includes %s", [path])
}

# Integrity: untrusted content can steer the model, so writing a file waits for you while
# such content is in the conversation. A yes covers one write.

ask contains reason if {
	writes_file(request)
	some source in input.label.untrusted
	reason := sprintf("conversation includes content from %s", [source])
}
