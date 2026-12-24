#!/usr/bin/env python3
"""Download MNIST (OpenML 554) and Fashion-MNIST (OpenML 40996) with scikit-learn into a directory you choose.

  fetch_data.py DIR

Writes, for each dataset NAME in (mnist, fmnist):

  DIR/NAME_X.npy                 uint8, n x 784, OpenML row order
  DIR/NAME_y.npy                 uint8 labels
  DIR/NAME-images.idx3-ubyte     the same rows as an IDX file (for the IDX loader)
  DIR/NAME-labels.idx1-ubyte     the same labels as an IDX file

and prints the shape and sha256 of each file. The OpenML download cache goes to DIR/openml. The datasets are not
part of the repository: choose a DIR outside it. Requirements: examples/requirements.txt (numpy, scikit-learn).
"""

import hashlib
import os
import struct
import sys

import numpy as np


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 22), b""):
            h.update(chunk)
    return h.hexdigest()


def main():
    if len(sys.argv) != 2 or sys.argv[1] in ("-h", "--help"):
        print(__doc__.strip())
        sys.exit(0 if len(sys.argv) == 2 else 2)
    from sklearn.datasets import fetch_openml

    data = sys.argv[1]
    os.makedirs(data, exist_ok=True)
    for name, did in (("mnist", 554), ("fmnist", 40996)):
        x, y = fetch_openml(
            data_id=did, return_X_y=True, as_frame=False, parser="liac-arff", data_home=os.path.join(data, "openml")
        )
        x = np.ascontiguousarray(x.astype(np.uint8))
        y = np.asarray(y).astype(np.uint8)
        np.save(os.path.join(data, f"{name}_X.npy"), x)
        np.save(os.path.join(data, f"{name}_y.npy"), y)
        with open(os.path.join(data, f"{name}-images.idx3-ubyte"), "wb") as f:
            f.write(struct.pack(">IIII", 0x803, x.shape[0], 28, 28))
            f.write(x.tobytes())
        with open(os.path.join(data, f"{name}-labels.idx1-ubyte"), "wb") as f:
            f.write(struct.pack(">II", 0x801, y.shape[0]))
            f.write(y.tobytes())
        for fn in (f"{name}_X.npy", f"{name}_y.npy", f"{name}-images.idx3-ubyte", f"{name}-labels.idx1-ubyte"):
            print(fn, x.shape, sha256_file(os.path.join(data, fn)))


if __name__ == "__main__":
    main()
