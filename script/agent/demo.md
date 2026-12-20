# Agent loop demo

A definition and two uses: \def{alpha}{A}

Inline math $alpha + alpha$ and display math:

$$\frac{1}{2}$$ {#eq:half}

```figure kind=pty launch="top" w=640 h=360
```

See [@eq:half] and [@smith2020] for the reference.

\bibliography(#bibstart, #bibend, notes, format: "bibtex")
#bibstart@article{inline2021, title={Inline Paper}, author={Doe, Jane}, year={2021}}#bibend

Cited via \cite(#bibstart, #bibend, "inline2021") and anchored at \ref(#anchor).

#anchor Anchor text.

\bibliography(#yamlstart, #yamlend, yamlrefs, format: "yaml")
#yamlstart
crazy-rich:
  type: Book
  title: Crazy Rich Asians
  author: Kwan, Kevin
  date: 2014
#yamlend

Cited via \cite(#yamlstart, #yamlend, "crazy-rich").
