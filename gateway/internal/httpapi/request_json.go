package httpapi

import (
	"bytes"
	"encoding/json"
	"io"
	"mime"
	"net/http"
	"strings"
	"unicode/utf8"
)

const (
	fieldRequired     = "Field required"
	invalidJSONObject = "Input should be a valid dictionary or object to extract fields from"
	invalidString     = "Input should be a valid string"
	invalidBoolean    = "Input should be a valid boolean"
)

var errMissingBody = &Error{Status: 422, Detail: fieldRequired}

type requestBody struct {
	data   []byte
	isJSON bool
}

// Read and parse JSON syntax before endpoint dependencies run. Object and field
// validation follows those dependencies, matching the gateway's wire ordering.
func readRequestBody(w http.ResponseWriter, r *http.Request) (requestBody, error) {
	data, err := io.ReadAll(http.MaxBytesReader(limitWriter(w), r.Body, HardFrameBytes))
	if err != nil {
		return requestBody{}, &Error{Status: 400, Detail: "There was an error parsing the body"}
	}
	mediaType, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	isJSON := err == nil && strings.HasPrefix(mediaType, "application/") &&
		(mediaType == "application/json" || strings.HasSuffix(mediaType, "+json"))
	if len(data) != 0 && isJSON {
		if !utf8.Valid(data) {
			return requestBody{}, &Error{Status: 400, Detail: "There was an error parsing the body"}
		}
		// Python's JSON decoder accepts a UTF-8 BOM on byte input.
		data = bytes.TrimPrefix(data, []byte("\ufeff"))
		if !json.Valid(data) {
			return requestBody{}, &Error{Status: 422, Detail: "JSON decode error"}
		}
	}
	return requestBody{data: data, isJSON: isJSON}, nil
}

func (b requestBody) requireObject() error {
	if len(b.data) == 0 {
		return errMissingBody
	}
	if !b.isJSON || !bytes.HasPrefix(bytes.TrimSpace(b.data), []byte("{")) {
		return &Error{Status: 422, Detail: invalidJSONObject}
	}
	return nil
}

func (b requestBody) fields() (map[string]json.RawMessage, error) {
	if err := b.requireObject(); err != nil {
		return nil, err
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(b.data, &fields); err != nil {
		return nil, err
	}
	return fields, nil
}

// DecodeJSON decodes a JSON request object into a DTO after checking the body
// and rejecting strings Go's decoder would silently replace.
func DecodeJSON(w http.ResponseWriter, r *http.Request, dst any) error {
	body, err := readRequestBody(w, r)
	if err != nil {
		return err
	}
	if err := body.requireObject(); err != nil {
		return err
	}
	if err := json.Unmarshal(body.data, dst); err != nil {
		return &Error{Status: 422, Detail: "Invalid request body"}
	}
	if field := unicodeField(body.data, ""); field != "" {
		return unicodeError(field)
	}
	return nil
}

type validationIssues []string

func (v validationIssues) err() error {
	if len(v) == 0 {
		return nil
	}
	return &Error{Status: 422, Detail: strings.Join(v, "; ")}
}

func (v *validationIssues) decode(raw json.RawMessage, required bool, invalid string, dst any) {
	if raw == nil {
		if required {
			*v = append(*v, fieldRequired)
		}
		return
	}
	if (required && bytes.Equal(raw, []byte("null"))) || json.Unmarshal(raw, dst) != nil {
		*v = append(*v, invalid)
	}
}
