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

# Provenance: what a call brings into the conversation once it returns, ok or error. A
# private file brings its path, a draft brings the label it was written with, and a web
# response or an untrusted tool's result brings its source.

trusted_tools := {"notes-tools"}

incoming contains private_label(request.path) if {
	reads_file(request)
	under(request.path, private_dir)
}

incoming contains draft_label(request.path, input.drafts) if {
	reads_file(request)
	under(request.path, drafts_dir)
}

incoming contains untrusted_label(sprintf("web:%s", [request.host])) if {
	request.action == "http.request"
	not model_reply
}

incoming contains untrusted_label(sprintf("tool:%s", [request.callee])) if {
	request.action == "tool.call"
	request.caller == "agent"
	not request.callee in trusted_tools
}

default model_reply := false

model_reply if {
	request.caller == "agent"
	request.host == model_host
}

# A draft this session never wrote may hold anything, so it counts as private and untrusted.
draft_label(path, drafts) := drafts[path]

draft_label(path, drafts) := label({path}, {sprintf("file:%s", [path])}) if not drafts[path]

written_drafts[request.path] := label_after_write if {
	writes_file(request)
	under(request.path, drafts_dir)
}

label_after_write := input.label if request.replaces

label_after_write := joined(input.label, draft_label(request.path, input.drafts)) if not request.replaces

# Confidentiality: private data may leave only for hosts allowed to receive it. A host may
# receive a file if it's a private-data host or you granted it that file. Only a yes to the
# agent's own request to the model host is remembered, for that file; any other yes covers
# one request.

default private_data_hosts := set()

# The host supplies PRIVATE_DATA_HOSTS as data when it loads the policy.
# regal ignore:unresolved-reference
private_data_hosts := data.private_data_hosts

release(tag, host, remember) := {
	"kind": "release",
	"tag": tag,
	"host": host,
	"remember": remember,
}

describe(question) := sprintf("conversation includes %s, which %s may not receive", [question.tag, question.host]) if {
	question.kind == "release"
}

may_receive contains tag if {
	request.host in private_data_hosts
	some tag in input.label.private
}

may_receive contains grant.tag if {
	model_reply
	some grant in input.grants
	grant.host == request.host
}

ask contains release(tag, request.host, model_reply) if {
	request.action == "http.request"
	some tag in input.label.private
	not tag in may_receive
}

# Integrity: untrusted content can steer the model, so its consequential choices (writing
# a note, fetching a URL it picked, or any tool not listed as read-only) wait for you while
# such content is in the conversation. The question shows the actual text or URL. A URL
# you typed yourself is not the model's choice. A yes covers one call.

ask contains act(request, input.label.untrusted) if {
	request.action == "tool.call"
	request.caller == "agent"
	not request.tool in read_only_tools
	count(input.label.untrusted) > 0
	not url_typed_by_user
}

read_only_tools := {
	"notes-tools.list-notes",
	"notes-tools.read-note",
	"weather-tools.get-weather",
}

url_typed_by_user if {
	request.tool == "web-tools.fetch"
	request.arguments[0] in typed_urls
}

typed_urls contains url if {
	some message in input.user_messages
	some word in split(strings.replace_n({"\n": " ", "\r": " ", "\t": " "}, message), " ")
	url := trim(word, `.,;:!?)("'<>`)
	url != ""
}

act(item, sources) := {
	"kind": "act",
	"tool": item.tool,
	"arguments": item.arguments,
	"sources": sort(sources),
}

# Each concern describes its own questions, in its own section.
# regal ignore:messy-rule
describe(question) := sprintf("conversation includes content from %s", [concat(", ", question.sources)]) if {
	question.kind == "act"
}
