<script lang="ts">
  // Placeholder shell: real views (score picker, export queue, preview)
  // arrive once the Tauri bridge is up.
  let count = 0;
</script>

<main>
  <h1>Scoreline</h1>
  <p class="tagline">Sheet-scroll overlays for real recordings.</p>
  <button onclick={() => (count += 1)}>
    GUI scaffolding works — clicked {count} {count === 1 ? "time" : "times"}
  </button>
</main>

<style>
  main {
    text-align: center;
    background: var(--paper);
    padding: 3rem 4rem;
    border-radius: 12px;
    box-shadow: 0 12px 40px rgb(0 0 0 / 45%);
  }
  h1 {
    font-size: 2rem;
    letter-spacing: 0.02em;
  }
  .tagline {
    margin: 0.5rem 0 1.5rem;
    color: #6b6257;
  }
  button {
    font: inherit;
    padding: 0.5rem 1.2rem;
    border: 1px solid #c9c2b4;
    border-radius: 8px;
    background: white;
    cursor: pointer;
  }
  button:hover {
    border-color: var(--accent-mint);
  }
</style>
