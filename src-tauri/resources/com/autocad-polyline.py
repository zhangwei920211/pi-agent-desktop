import json
import math
import sys

import pythoncom
from win32com.client import VARIANT, GetActiveObject


def normalize(spec):
    if not isinstance(spec, dict):
        raise TypeError("expected a polyline object")
    points = spec.get("points")
    if not isinstance(points, list) or len(points) < 2:
        raise ValueError("at least two vertices required")
    coords = []
    for point in points:
        if not isinstance(point, list) or len(point) != 2:
            raise ValueError("expected [x, y]")
        for value in point:
            if type(value) not in (int, float) or not math.isfinite(value):
                raise ValueError("expected finite numeric coordinates")
            coords.append(float(value))
    layer = spec.get("layer", "")
    closed = spec.get("closed", False)
    if not isinstance(layer, str) or not isinstance(closed, bool):
        raise TypeError("expected string layer and boolean closed")
    return VARIANT(pythoncom.VT_ARRAY | pythoncom.VT_R8, coords), layer.strip(), closed


def main():
    handles = []
    result = {
        "script": "autocad-com-bridge",
        "operation": "acad_draw_polyline_batch",
        "handles": handles,
    }
    code = "invalid_payload"
    try:
        if (
            len(sys.argv) != 6
            or sys.argv[1:4] != ["--operation", result["operation"], "--hwnd"]
            or sys.argv[5] != "--payload-stdin"
        ):
            raise ValueError("invalid operation or arguments")
        hwnd = int(sys.argv[4])
        result["hwnd"] = hwnd
        payload = json.load(sys.stdin.buffer)
        specs = payload.get("polylines", [payload])
        if not isinstance(specs, list) or not specs:
            raise ValueError("expected a nonempty batch")
        batch = [normalize(spec) for spec in specs]
        code = "com_unavailable"
        app = GetActiveObject("AutoCAD.Application")
        if not hwnd or app.HWND & 0xFFFFFFFF != hwnd:
            code = "com_target_mismatch"
            raise ValueError("AutoCAD target window mismatch")
        code = "com_no_active_document"
        doc = app.ActiveDocument
        space = doc.ModelSpace
        result["document"] = doc.Name
        code = "com_operation_failed"
        for layer in {item[1] for item in batch if item[1]}:
            if doc.Layers.Item(layer).Lock:
                raise ValueError("locked layer")
        for coords, layer, closed in batch:
            line = space.AddLightWeightPolyline(coords)
            handles.append(line.Handle)
            if layer:
                line.Layer = layer
            if closed:
                line.Closed = True
        result.update(ok=True, createdCount=len(handles))
    except (
        pythoncom.com_error,
        AttributeError,
        TypeError,
        ValueError,
        OverflowError,
    ) as error:
        result.update(ok=False, code=code, error=str(error))
    print(json.dumps(result, separators=(",", ":")))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
