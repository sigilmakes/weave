---
name: read-image
description: Load an on-disk image (PNG, JPEG, GIF, WebP) into the model's context as a viewable attachment so the model can directly SEE it. This is the reader name for image input; attach_image remains supported and does the same work. Requires a vision-capable model.
---

# Read Image

Load on-disk images into the model's context as multimodal attachments. The
image is sent to the model the same way a pasted image is, so the model can
actually look at it.

`read_image` is the current reader name. The older `attach_image` package is
still installed and does exactly the same work with the same limits; either
name works.

## When to use this

- The user points at an image file and wants you to look at it.
- You need to read text, a chart, a diagram, or a layout from an image.
- A screenshot needs visual interpretation.

## When NOT to use this

For *programmatic* work on an image - measuring pixels, cropping, resizing,
computing a hash, comparing files byte-by-byte - open it in the kernel with a
library instead:

```python
from PIL import Image
img = Image.open("diagram.png")
print(img.size)
```

That path does not put the image in the model's context; it only lets you
compute over it. Use `read_image` when you need to *see* the image.

## Usage

Call the prepared `read_image` import directly in the Python kernel:

```python
print(await read_image("diagram.png"))
print(await read_image("a.png", "b.jpg"))
```

The skill resizes and compresses large images before loading them into
context. Animated images that need compression are flattened to their first
frame. Transparent images that need compression are composited onto a neutral
gray background. Extremely large images are rejected by pixel count before
full processing. The original file is left untouched.

Supported formats: PNG, JPEG, GIF, WebP. The skill errors if a file is not a
supported image, or if the current model is not vision-capable.
