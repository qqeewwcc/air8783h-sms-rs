import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import App from './App';
import { createRuntimeBridge } from './bridge';
import './styles.css';

const bridge = createRuntimeBridge();

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <App bridge={bridge} />
  </StrictMode>,
);
