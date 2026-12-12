// Seeded bad script for the dependents lint: two writers into held rows, one receiver it cannot
// resolve, and a comment that must not count.
function oneLineWriter() {
  document.getElementById('one-line-target').disabled = true;
}

function variableWriter() {
  const field = document.getElementById('variable-target');
  field.disabled = true;
}

function unresolvedWriter(el) {
  el.disabled = false;
}

// document.getElementById('missing-child').disabled = true;
