// Three native dialog calls, and four lines that must not count.
function bad() {
  if (!confirm(`Turn it off?`)) return;
  window.alert('Saved');
  const name = prompt('Name?');
  askConfirm('Turn it off?', 'It stops.', 'Turn off', true);
  thing.confirm('x');
  // confirm('in a comment');
  return name;
}
