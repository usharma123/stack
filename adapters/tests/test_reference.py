import json

import pytest
import reference


def test_the_vectors_are_what_the_reference_computes():
    assert json.loads(reference.VECTORS.read_text()) == reference.vectors()


@pytest.mark.parametrize("value", [0.7, 2**63, {"a": [1.0]}])
def test_a_number_that_is_no_64_bit_integer_has_no_name(value):
    with pytest.raises(ValueError):
        reference.digest(value)
