package settings

import (
	"fmt"
	"strings"
)

func fieldString(value any, key string) (string, bool) {
	object, _ := value.(map[string]any)
	text, ok := object[key].(string)
	return text, ok
}

func fieldList(value any, key string) []any {
	object, _ := value.(map[string]any)
	list, _ := object[key].([]any)
	return list
}

type modelDeclaration struct {
	path     string
	ref      ModelRef
	valid    bool
	explicit bool
	hasOwner bool
	window   int
	keep     int
}

func modelDeclarations(providers []any) [][]modelDeclaration {
	modelNode := catalog.child("providers").Element.child("models").Element
	defaultWindow, _ := asInt(modelNode.child("context_window_tokens").Default)
	defaultKeep, _ := asInt(modelNode.child("keep_recent_tokens").Default)
	out := make([][]modelDeclaration, len(providers))
	for index, provider := range providers {
		providerName, hasOwner := fieldString(provider, "name")
		path := indexPath("providers", index) + ".models"
		for modelIndex, raw := range fieldList(provider, "models") {
			model, _ := raw.(map[string]any)
			name, nameOK := model["name"].(string)
			id, idOK := model["id"].(string)
			explicit := id != ""
			if !explicit {
				id = name
			}
			window, ok := model["context_window_tokens"].(int)
			if !ok {
				window = defaultWindow
			}
			keep, ok := model["keep_recent_tokens"].(int)
			if !ok {
				keep = defaultKeep
			}
			out[index] = append(out[index], modelDeclaration{
				path: indexPath(path, modelIndex), ref: ModelRef{ID: id, Name: name, ProviderName: providerName},
				valid:    nameOK && name != "" && name == strings.TrimSpace(name) && (idOK || model["id"] == nil),
				explicit: explicit, hasOwner: hasOwner, window: window, keep: keep,
			})
		}
	}
	return out
}

func crossProblems(values map[string]any) []Problem {
	var out []Problem
	providers := fieldList(values, "providers")
	agents := fieldList(values, "agents")
	declarations := modelDeclarations(providers)
	for _, provider := range declarations {
		out = append(out, duplicateModelNames(provider)...)
	}
	if belowMinItems(catalog.child("agents"), len(agents)) {
		out = append(out, problem("agents", EmptyList, "agents list cannot be empty", "至少声明一个 agent，并让它引用某个 model id"))
	}
	if belowMinItems(catalog.child("providers"), len(providers)) {
		out = append(out, problem("providers", EmptyList, "providers list cannot be empty", "至少声明一个 provider（模型目录的唯一来源）"))
	}
	out = append(out, duplicateNames(providers, "providers", "provider")...)
	out = append(out, duplicateNames(agents, "agents", "agent")...)
	var refs []ModelRef
	owners := make(map[string]modelDeclaration)
	for index, models := range declarations {
		if name, ok := fieldString(providers[index], "name"); ok && belowMinItems(catalog.child("providers").Element.child("models"), len(models)) {
			out = append(out, problem(indexPath("providers", index)+".models", MissingRequired,
				fmt.Sprintf("provider '%s' declares no models: providers[].models must declare at least one model (the model catalog comes from configuration only)", name),
				"给该 provider 至少声明一个模型"))
		}
		for _, model := range models {
			if !model.valid {
				continue
			}
			refs = append(refs, model.ref)
			if first, ok := owners[model.ref.ID]; !ok {
				owners[model.ref.ID] = model
			} else if first.hasOwner && model.hasOwner {
				out = append(out, duplicateModelID(first, model))
			}
		}
	}
	for _, models := range declarations {
		for _, model := range models {
			if model.valid && model.window <= model.keep {
				out = append(out, problem(model.path+".keep_recent_tokens", InvalidValue,
					fmt.Sprintf("model '%s': keep_recent_tokens (%d) must be less than context_window_tokens (%d)", model.ref.Name, model.keep, model.window),
					"把 keep_recent_tokens 调小（压缩保留区必须小于上下文窗口）"))
			}
		}
	}
	if len(refs) > 0 {
		for index, agent := range agents {
			id, ok := fieldString(agent, "model")
			if _, found := owners[strings.TrimSpace(id)]; ok && !found {
				out = append(out, problem(indexPath("agents", index)+".model", UnknownReference,
					unknownModelMessage(refs, id), "把 agents[].model 改成上面列出的某个 id"))
			}
		}
	}
	return out
}

func belowMinItems(node *SettingNode, length int) bool {
	return node.MinItems != nil && length < *node.MinItems
}

func duplicateModelNames(provider []modelDeclaration) []Problem {
	var out []Problem
	seen := make(map[string]int)
	for _, model := range provider {
		if !model.valid {
			continue
		}
		name := model.ref.Name
		seen[name]++
		if seen[name] == 2 {
			out = append(out, problem(model.path+".name", Duplicate,
				fmt.Sprintf("duplicate model name: '%s'", name), "同一个 provider 内两条声明的调用名不能重复"))
		}
	}
	return out
}

func duplicateNames(list []any, path, label string) []Problem {
	var out []Problem
	seen := make(map[string]int)
	for index, raw := range list {
		if name, ok := fieldString(raw, "name"); ok {
			seen[name]++
			if seen[name] == 2 {
				out = append(out, problem(indexPath(path, index)+".name", Duplicate,
					fmt.Sprintf("duplicate %s name: '%s'", label, name), "重命名其中一个 "+label))
			}
		}
	}
	return out
}

func duplicateModelID(first, second modelDeclaration) Problem {
	owner := first.ref.ProviderName
	ref := second.ref
	var conflict string
	if owner == ref.ProviderName {
		conflict = fmt.Sprintf("duplicate model id '%s' declared twice by provider '%s'.", ref.ID, owner)
	} else {
		conflict = fmt.Sprintf("duplicate model id '%s': declared by provider '%s' and provider '%s'.", ref.ID, owner, ref.ProviderName)
	}
	field := ".name"
	if second.explicit {
		field = ".id"
	}
	return problem(second.path+field, Duplicate, fmt.Sprintf("%s\nGive one an explicit id, e.g.:\n  - id: %s-%s\n    name: %s",
		conflict, ref.ProviderName, ref.Name, ref.Name), "给其中一个声明显式 id（id 是全局唯一引用词）")
}

func unknownModelMessage(refs []ModelRef, id string) string {
	ids := make([]string, 0, min(len(refs), 11))
	for _, ref := range refs[:min(10, len(refs))] {
		ids = append(ids, ref.ID)
	}
	if len(refs) > 10 {
		ids = append(ids, "…")
	}
	message := fmt.Sprintf("unknown model id '%s'; available ids: %s", id, strings.Join(ids, ", "))
	wanted := strings.TrimSpace(id)
	var hints []string
	var matchedID string
	for _, ref := range refs {
		if ref.Name == wanted {
			hints = append(hints, fmt.Sprintf("'%s' (provider '%s')", ref.ID, ref.ProviderName))
			matchedID = ref.ID
		}
	}
	if len(hints) == 0 {
		return message
	}
	noun, target := "model ids", "send one of those ids"
	if len(hints) == 1 {
		noun, target = "model id", fmt.Sprintf("send '%s'", matchedID)
	}
	return fmt.Sprintf("%s; note: '%s' is the call name of %s %s — declare an explicit id or %s",
		message, id, noun, strings.Join(hints, " and "), target)
}
