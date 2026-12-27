import React from 'react';
import { render, screen } from '@testing-library/react';
import { HashRouter } from 'react-router-dom';
import App from './App';

test('renders the home page', async () => {
  global.fetch = jest.fn().mockResolvedValue({
    ok: true,
    json: async () => ['x86_64-unknown-linux-gnu'],
  });
  render(
    <HashRouter>
      <App />
    </HashRouter>
  );
  expect(screen.getByText('Welcome to Crates Registry')).toBeInTheDocument();
  expect(
    await screen.findByRole('button', { name: 'x86_64-unknown-linux-gnu' })
  ).toBeInTheDocument();
});
