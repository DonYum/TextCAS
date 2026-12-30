package textcas

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"sort"
)

const (
	// MaxTreeDepth is the maximum depth of a Schema 1 recursive tree node (spec/tree.schema.json).
	MaxTreeDepth uint32 = 12
	// TreeFanout is the maximum number of child entries in a single tree node.
	TreeFanout = 64
	// MaxTreeNodeBytes is the maximum canonical JSON byte length of a single tree node.
	MaxTreeNodeBytes = 16384
)

type treeNode struct {
	Depth   uint32          `json:"depth"`
	Entries []ManifestEntry `json:"entries"`
}

func marshalCanonicalTreeNode(node treeNode) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(node); err != nil {
		return nil, err
	}
	// json.Encoder appends a trailing '\n'; canonical tree JSON has no trailing newline.
	out := buf.Bytes()
	if len(out) > 0 && out[len(out)-1] == '\n' {
		out = out[:len(out)-1]
	}
	return out, nil
}

// TreeChildren verifies a single Schema 1 tree node blob against entry (hash, UTF-8,
// canonical JSON encoding, depth, fanout, child types/depths, and expanded size) and returns
// its child entries. Strictly decreasing depth prevents cycles while allowing shared DAG nodes.
func TreeChildren(alg HashAlg, entry ManifestEntry, data []byte) ([]ManifestEntry, error) {
	if entry.Type != EntryTypeTree || entry.Depth == nil {
		return nil, fmt.Errorf("%w: missing tree depth", ErrInvalidTree)
	}
	depth := *entry.Depth
	if depth < 1 || depth > MaxTreeDepth || len(data) > MaxTreeNodeBytes {
		return nil, fmt.Errorf("%w: node exceeds limits", ErrInvalidTree)
	}
	if _, err := VerifyChunk(alg, entry.Hash, uint64(len(data)), data); err != nil {
		return nil, err
	}

	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	var node treeNode
	if err := dec.Decode(&node); err != nil {
		return nil, fmt.Errorf("%w: invalid node JSON: %v", ErrInvalidTree, err)
	}
	// Reject any trailing tokens or whitespace (canonical check also catches whitespace).
	var extra any
	if err := dec.Decode(&extra); err != io.EOF {
		return nil, fmt.Errorf("%w: trailing content in node JSON", ErrInvalidTree)
	}

	if node.Depth != depth || len(node.Entries) < 1 || len(node.Entries) > TreeFanout {
		return nil, fmt.Errorf("%w: noncanonical node, depth or fanout", ErrInvalidTree)
	}
	canonical, err := marshalCanonicalTreeNode(node)
	if err != nil {
		return nil, fmt.Errorf("%w: invalid encoding: %v", ErrInvalidTree, err)
	}
	if !bytes.Equal(canonical, data) {
		return nil, fmt.Errorf("%w: noncanonical node, depth or fanout", ErrInvalidTree)
	}

	var actual uint64
	for _, child := range node.Entries {
		switch child.Type {
		case EntryTypeChunk:
			if depth != 1 || child.Size == 0 {
				return nil, fmt.Errorf("%w: invalid child type, size or depth", ErrInvalidTree)
			}
		case EntryTypeTree:
			if depth <= 1 || child.Depth == nil || *child.Depth != depth-1 || child.Hash == entry.Hash || child.Size == 0 {
				return nil, fmt.Errorf("%w: invalid child type, size or depth", ErrInvalidTree)
			}
		default:
			return nil, fmt.Errorf("%w: invalid child type, size or depth", ErrInvalidTree)
		}
		bl := child.ByteLen()
		if actual > ^uint64(0)-bl {
			return nil, fmt.Errorf("%w: size overflow", ErrInvalidTree)
		}
		actual += bl
	}
	if actual != entry.Size {
		return nil, fmt.Errorf("%w: %s expected %d bytes, got %d bytes", ErrSizeMismatch, entry.Hash, entry.Size, actual)
	}
	return node.Entries, nil
}

// MissingChunks resolves chunk and tree node hashes progressively from the outside in.
// Supply cumulative verified chunks on each call until the returned slice is empty.
func MissingChunks(m *Manifest, chunks map[string][]byte) ([]string, error) {
	if err := m.ValidateStructure(); err != nil {
		return nil, err
	}
	seen := make(map[string]struct{})
	missing := make(map[string]struct{})
	pending := make([]ManifestEntry, len(m.Entries))
	copy(pending, m.Entries)

	for len(pending) > 0 {
		entry := pending[len(pending)-1]
		pending = pending[:len(pending)-1]
		switch entry.Type {
		case EntryTypeInline:
			continue
		case EntryTypeChunk, EntryTypeTree:
			raw, ok := chunks[entry.Hash]
			if !ok {
				missing[entry.Hash] = struct{}{}
				continue
			}
			if entry.Type == EntryTypeTree {
				if _, already := seen[entry.Hash]; !already {
					seen[entry.Hash] = struct{}{}
					children, err := TreeChildren(m.HashAlg, entry, raw)
					if err != nil {
						return nil, err
					}
					pending = append(pending, children...)
				}
			}
		}
	}

	out := make([]string, 0, len(missing))
	for h := range missing {
		out = append(out, h)
	}
	sort.Strings(out)
	return out, nil
}
