package assistant

# Engine: the decision ladder and the descriptions every rule of the policy shares.

model_host := data.model_host

# METADATA
# description: Whether to allow input.event, ask you first or deny it, with the reasons.
# entrypoint: true
default decision := {"verdict": "deny", "reasons": {"policy has no decision"}, "effect": "evaluate policy", "consent": set(), "remember": false}

decision := verdict("deny", deny) if count(deny) > 0
else := verdict("ask", pending_ask) if {
	allow
	count(pending_ask) > 0
}
else := verdict("allow", set()) if allow
else := verdict("deny", {sprintf("%s may not %s", [request.caller, effect(request)])})

verdict(name, reasons) := {
	"verdict": name,
	"reasons": reasons,
	"effect": effect(request),
	"consent": consent,
	"remember": remember,
}

consent contains consent_key(request, reason) if some reason in pending_ask

pending_ask contains reason if {
	some reason in ask
	key := consent_key(request, reason)
	not key in input.approved
	not key in input.refused
}

deny contains reason if {
	some reason in ask
	consent_key(request, reason) in input.refused
}

host_allowed(hosts, host) if "*" in hosts
host_allowed(hosts, host) if host in hosts

# METADATA
# description: What input.event brought into the conversation once it returned, and the label of each draft it wrote.
# entrypoint: true
recorded := {"incoming": union_of(incoming), "drafts": written_drafts}

label(private, untrusted) := {"private": private, "untrusted": untrusted}

private_label(tag) := label({tag}, set())

untrusted_label(source) := label(set(), {source})

union_of(labels) := label(
	{tag | some part in labels; some tag in part.private},
	{source | some part in labels; some source in part.untrusted},
)

joined(first, second) := union_of([first, second])

reads_file(item) if item.action in {"fs.read", "fs.read-write"}
writes_file(item) if item.action in {"fs.write", "fs.read-write"}

consent_key(item, reason) := sprintf("%s|%s|%s", [item.caller, effect(item), reason])

effect(item) := sprintf("read %s", [item.path]) if item.action == "fs.read"
else := sprintf("write %s", [item.path]) if item.action == "fs.write"
else := sprintf("read and write %s", [item.path]) if item.action == "fs.read-write"
else := sprintf("list %s", [item.path]) if item.action == "fs.list"
else := sprintf("inspect %s", [item.path]) if item.action == "fs.stat"
else := sprintf("delete %s", [item.path]) if item.action == "fs.delete"
else := sprintf("rename %s to %s", [item.path, item.to]) if item.action == "fs.rename"
else := sprintf("link %s to %s", [item.path, item.to]) if item.action == "fs.link"
else := sprintf("create directory %s", [item.path]) if item.action == "fs.mkdir"
else := sprintf("make a request to %s", [item.host]) if {
	item.action == "http.request"
	item.caller == "agent"
} else := sprintf("make a request to %s", [item.url]) if item.action == "http.request"
else := "read its environment" if item.action == "env.read"
else := sprintf("call %s", [item.tool]) if {
	item.action == "tool.call"
	item.caller != "host"
}
else := sprintf("call %s", [item.call]) if item.action == "other"
else := ""

under(path, directory) if path == directory
under(path, directory) if startswith(path, sprintf("%s/", [directory]))
